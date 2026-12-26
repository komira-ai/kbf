//! The pack index's calls in a burst bigger than its connections ([`Queued`]), over a stand-in
//! of the state store's pool that fails a call as the store's pool does once the call has waited
//! the store's checkout wait ([`Crowded`]), and a stand-in clock that only the test moves
//! ([`Ticks`]). No test sleeps or reads the wall clock: each waits for the event it needs (calls
//! holding a connection, a call reading the clock as its wait begins).

use std::num::NonZeroU32;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kbf_pack_index::action::ActionStore as _;
use kbf_pack_index::crowded::{CHECKOUT_WAIT, Crowded, Ticks};
use kbf_pack_index::queue::Queued;
use kbf_pack_index::share::{ServerLimits, Share};
use kbf_pack_index::{BlobDigest, Location, NewPack, PackBlob, PackIndex, PackIndexError};
use kbf_state::StoreError;

/// The connections of the stand-in pool.
const PLACES: usize = 2;

/// The key of the one pack the index holds.
const KEY: &str = "cas/f/fe1/1/1";

/// The share of a server that leaves the index [`PLACES`] connections: 13 less 3 reserved, one
/// frontend, and the state store's own pool of 8.
fn share() -> Share {
    let server = ServerLimits {
        max_connections: 13,
        reserved: 3,
    };
    Share::of(server, NonZeroU32::MIN, 8).expect("room for the index")
}

fn digest(n: u8) -> BlobDigest {
    BlobDigest {
        hash: [n; 32],
        size: 10,
    }
}

/// The pack under [`KEY`], with the blobs 1 to 4 in it.
fn pack() -> NewPack {
    let blobs = (1..=4u8)
        .map(|n| PackBlob {
            digest: digest(n),
            offset: u64::from(n - 1) * 10,
        })
        .collect();
    NewPack {
        key: KEY.to_owned(),
        writer: "fe1".to_owned(),
        size: 40,
        blobs,
    }
}

/// The pack keys a locate answered, one for each digest asked.
fn keys(
    located: Result<Vec<Option<Location>>, PackIndexError>,
) -> Result<Vec<Option<String>>, PackIndexError> {
    located.map(|found| {
        found
            .into_iter()
            .map(|at| at.map(|at| at.pack_key))
            .collect()
    })
}

/// A queued index over the stand-in pool, holding [`pack`].
struct Rig {
    queued: Arc<Queued<Crowded>>,
    ticks: Arc<Ticks>,
}

fn rig() -> Rig {
    let ticks = Arc::new(Ticks::default());
    let crowded = Crowded::new(PLACES, Arc::clone(&ticks));
    let queued = Arc::new(Queued::new(crowded, share(), ticks.clone()));
    queued.record_pack(&pack()).expect("recorded");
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

    /// Starts `call` and returns once it waits: once it has read the clock as its wait began.
    fn start_waiting<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Queued<Crowded>) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let seen = self.ticks.reads();
        let started = self.start(call);
        self.ticks.wait_past(seen);
        started
    }

    /// Takes every connection with calls that keep it until they are let go, and returns once
    /// they hold them.
    fn fill(&self) -> Vec<JoinHandle<Result<Vec<Option<Location>>, PackIndexError>>> {
        self.crowd().hold(PLACES);
        let holders = (0..PLACES)
            .map(|n| {
                let asked = digest(100 + u8::try_from(n).expect("a few"));
                self.start(move |queued| queued.locate(&[asked]))
            })
            .collect();
        self.crowd().wait_held(PLACES);
        holders
    }

    /// Lets the holders of [`Rig::fill`] go, those still held among them, and checks that each
    /// was answered.
    fn empty(&self, holders: Vec<JoinHandle<Result<Vec<Option<Location>>, PackIndexError>>>) {
        self.crowd().let_go(holders.len());
        for holder in holders {
            let located = holder.join().expect("the holder ends");
            assert_eq!(
                keys(located),
                Ok(vec![None]),
                "a holder asks for no blob held"
            );
        }
    }

    /// How many of the calls that got a connection were `name`.
    fn entered(&self, name: &str) -> usize {
        self.crowd()
            .entered()
            .iter()
            .filter(|call| **call == name)
            .count()
    }
}

/// Asserts that a read that finds every connection in use waits, past the store's checkout wait
/// by the stand-in clock (where the store's pool would have failed it, "state store busy"),
/// and is answered once a connection comes back; that the wait is counted with the time it took
/// by the queue's clock; and that the pool never had more calls than connections.
#[test]
fn a_call_past_every_connection_waits_and_runs_when_one_comes_back() {
    let rig = rig();
    let holders = rig.fill();

    let waiting = rig.start_waiting(|queued| queued.locate(&[digest(1)]));
    rig.ticks.advance(CHECKOUT_WAIT + Duration::from_secs(1));
    rig.crowd().tick();
    rig.crowd().let_go(1);

    let located = waiting.join().expect("the call ends");
    assert_eq!(keys(located), Ok(vec![Some(KEY.to_owned())]));
    rig.empty(holders);
    let stats = rig.queued.stats();
    assert_eq!(stats.waits, 1);
    assert_eq!(stats.waited, Duration::from_secs(11));
    assert_eq!((stats.waiting, stats.in_use), (0, 0));
    assert_eq!(rig.crowd().most_in_use(), PLACES);
}

/// Asserts that calls waiting for a connection go in in the order they came: of two waiting
/// calls, the first gets the connection that comes back while the second still waits, and the
/// second gets the next.
#[test]
fn waiting_calls_go_in_in_the_order_they_came() {
    let rig = rig();
    let holders = rig.fill();
    let first = rig.start_waiting(|queued| queued.find_missing(&[digest(1)]));
    let second = rig.start_waiting(|queued| queued.locate(&[digest(2)]));
    assert_eq!(
        rig.queued.stats().waiting,
        2,
        "both calls wait in the queue"
    );

    rig.crowd().hold(1);
    rig.crowd().let_go(1);
    rig.crowd().wait_held(PLACES + 1);

    assert_eq!(rig.crowd().entered().last(), Some(&"find_missing"));
    assert_eq!(rig.queued.stats().waiting, 1, "the second call still waits");
    rig.crowd().let_go(PLACES);
    assert_eq!(first.join().expect("the first call ends"), Ok(vec![]));
    let located = second.join().expect("the second call ends");
    assert_eq!(keys(located), Ok(vec![Some(KEY.to_owned())]));
    rig.empty(holders);
    assert_eq!(rig.queued.stats().waits, 2);
}

/// Asserts that a locate asking exactly what a waiting locate asks takes that call's answer: the
/// stand-in pool runs one statement for the two, both get the same rows, and the second is
/// counted as coalesced and as a wait.
#[test]
fn a_locate_asking_what_a_waiting_locate_asks_takes_its_answer() {
    let rig = rig();
    let holders = rig.fill();
    let asked = [digest(1), digest(2)];
    let first = rig.start_waiting(move |queued| queued.locate(&asked));
    let second = rig.start_waiting(move |queued| queued.locate(&asked));
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.waiting, stats.coalesced),
        (1, 1),
        "one waits, one joined it"
    );

    rig.crowd().let_go(1);

    let first = keys(first.join().expect("the first call ends"));
    let second = keys(second.join().expect("the second call ends"));
    let rows = vec![Some(KEY.to_owned()), Some(KEY.to_owned())];
    assert_eq!(first, Ok(rows));
    assert_eq!(second, first);
    rig.empty(holders);
    assert_eq!(
        rig.entered("locate"),
        PLACES + 1,
        "the holders' and one for both"
    );
    let stats = rig.queued.stats();
    assert_eq!((stats.waits, stats.coalesced), (2, 1));
}

/// Asserts that the lookups of an action-cache hit are shared as a locate is: a get of an
/// action and a find of missing blobs, each asked again while the first waits, run one
/// statement each and answer both callers alike.
#[test]
fn the_lookups_of_an_action_cache_hit_are_shared_too() {
    let rig = rig();
    let action = digest(50);
    rig.queued.put_action(&action, b"result", &[]).expect("put");
    let holders = rig.fill();
    let get =
        move |queued: &Queued<Crowded>| queued.get_action(&action).map(|e| e.map(|e| e.result));
    let find = |queued: &Queued<Crowded>| queued.find_missing(&[digest(1), digest(60)]);
    let gets = [rig.start_waiting(get), rig.start_waiting(get)];
    let finds = [rig.start_waiting(find), rig.start_waiting(find)];
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.waiting, stats.coalesced),
        (2, 2),
        "two wait, two joined them"
    );

    rig.crowd().let_go(PLACES);

    for got in gets {
        let got = got.join().expect("the get ends");
        assert_eq!(got, Ok(Some(b"result".to_vec())));
    }
    for found in finds {
        let found = found.join().expect("the find ends");
        assert_eq!(found, Ok(vec![digest(60)]));
    }
    for holder in holders {
        holder.join().expect("the holder ends").expect("answered");
    }
    assert_eq!(rig.entered("get_action"), 1);
    assert_eq!(rig.entered("find_missing"), 1);
}

/// Asserts that a call whose statement has begun is not joined: a second locate of the same
/// blob, while the first holds a connection, runs a statement of its own and is answered
/// without waiting for the first.
#[test]
fn a_call_that_has_begun_is_not_joined() {
    let rig = rig();
    rig.crowd().hold(1);
    let asked = [digest(1)];
    let first = rig.start(move |queued| queued.locate(&asked));
    rig.crowd().wait_held(1);

    let second = rig.queued.locate(&asked);

    assert_eq!(keys(second), Ok(vec![Some(KEY.to_owned())]));
    assert_eq!(rig.entered("locate"), 2);
    assert_eq!(rig.queued.stats().coalesced, 0);
    rig.crowd().let_go(1);
    let first = keys(first.join().expect("the first call ends"));
    assert_eq!(first, Ok(vec![Some(KEY.to_owned())]));
}

/// Asserts that a call that ends without an answer (its thread panicked) fails the calls that
/// joined it, with an error that says so, gives its connection back, and leaves the index
/// answering the next call of the same rows.
#[test]
fn the_calls_that_joined_a_call_that_ends_without_an_answer_fail() {
    let rig = rig();
    let holders = rig.fill();
    let first = rig.start_waiting(|queued| queued.locate(&[digest(1)]));
    let second = rig.start_waiting(|queued| queued.locate(&[digest(1)]));
    assert_eq!(rig.queued.stats().waiting, 1, "one waits, one joined it");

    rig.crowd().panic_next();
    rig.crowd().let_go(1);

    assert!(first.join().is_err(), "the first call's thread panicked");
    let failed = second.join().expect("the second call ends");
    let ended = "the call whose answer this one waited for, which asked the same rows, ended \
                 without one";
    let ended = PackIndexError::Store(StoreError::Failed(ended.to_owned()));
    assert_eq!(failed, Err(ended));
    rig.empty(holders);
    assert_eq!(rig.queued.stats().in_use, 0);
    let again = keys(rig.queued.locate(&[digest(1)]));
    assert_eq!(again, Ok(vec![Some(KEY.to_owned())]));
}

/// Asserts that each call of the index goes through to it in its turn and is answered as the
/// index answers it, holding a connection only while it runs.
#[test]
fn every_call_goes_through_in_its_turn() {
    let rig = rig();
    let queued = &rig.queued;
    let action = digest(9);

    assert_eq!(
        queued.pack(KEY).expect("pack").map(|p| p.key),
        Some(KEY.to_owned())
    );
    assert_eq!(queued.touch(&[digest(1), digest(70)]), Ok(1));
    assert_eq!(queued.dead_packs(Duration::ZERO, 10), Ok(vec![]));
    let asked = [KEY.to_owned(), "gone".to_owned()];
    assert_eq!(
        queued.unreferenced_keys(&asked),
        Ok(vec!["gone".to_owned()])
    );
    assert!(
        !queued
            .put_action(&action, b"result", &[])
            .expect("put")
            .replaced
    );
    assert_eq!(queued.delete_action(&action), Ok(true));

    let entered = rig.crowd().entered();
    let calls = [
        "record_pack",
        "pack",
        "touch",
        "dead_packs",
        "unreferenced_keys",
    ];
    let actions = ["put_action", "delete_action"];
    assert_eq!(entered, [calls.as_slice(), actions.as_slice()].concat());
    let stats = queued.stats();
    assert_eq!((stats.in_use, stats.waits, stats.share), (0, 0, share()));
    assert_eq!(queued.queue_stats(), Some(stats));
}

/// Asserts that the stand-in pool fails a call as the store's pool does: a call that finds
/// every connection in use still waits a second short of the checkout wait, and fails with the
/// store's own words once it has waited the whole wait; a call that waits less is given the
/// connection that comes back.
#[test]
fn the_stand_in_pool_fails_a_call_that_waits_out_the_checkout_wait() {
    let ticks = Arc::new(Ticks::default());
    let crowded = Arc::new(Crowded::new(1, Arc::clone(&ticks)));
    let start = |call: fn(&Crowded) -> Result<usize, PackIndexError>| {
        let crowded = Arc::clone(&crowded);
        thread::spawn(move || call(&crowded))
    };
    crowded.hold(1);
    let holder = start(|crowded| crowded.touch(&[digest(1)]));
    crowded.wait_held(1);

    let seen = ticks.reads();
    let waiter = start(|crowded| crowded.touch(&[digest(2)]));
    ticks.wait_past(seen);
    ticks.advance(CHECKOUT_WAIT - Duration::from_secs(1));
    crowded.tick();
    assert_eq!(crowded.waiting(), 1, "not yet past the checkout wait");
    ticks.advance(Duration::from_secs(1));
    crowded.tick();

    let failed = waiter.join().expect("the waiter ends").expect_err("busy");
    assert_eq!(
        failed.to_string(),
        "state store busy: every one of the store's 1 connections stayed in use for 10s"
    );
    let seen = ticks.reads();
    let next = start(|crowded| crowded.touch(&[digest(3)]));
    ticks.wait_past(seen);
    crowded.let_go(1);
    assert_eq!(next.join().expect("the next call ends"), Ok(0));
    assert_eq!(holder.join().expect("the holder ends"), Ok(0));
    assert_eq!(crowded.waiting(), 0);
}

//! Two frontends' pack indexes on one Postgres server that has no connection left for them, each
//! opened as a frontend opens it with the default `--state-store-frontends` (one frontend): a
//! burst of reads on both is served, and no read fails because the server refused it a
//! connection: each index met the refusal, and its reads waited for its own connection.
//!
//! The test server is shared with every other test that runs at once, so this test does not
//! fill it. It plays the full server with a role of its own whose `CONNECTION LIMIT` is what the
//! two indexes already hold: the server refuses that role's next connection exactly as a full
//! server refuses one (`FATAL: too many connections for role`, SQLSTATE 53300, the code of
//! `sorry, too many clients already`). A superuser is not held to a role's limit, so the indexes
//! log in as the role.
//!
//! The reads are made to need a second connection on each index by a first read that holds the
//! index's one connection: it waits on a lock that the test takes on the `blob` table and lets
//! go of only once every other read of the burst has been made. Each step waits for the event it
//! needs (the server reporting the first reads waiting on the lock, each read of the burst ended
//! or waiting in the index's line), never for a length of time.

use std::thread::{self, JoinHandle};
use std::time::Duration;

use kbf_pack_index::{BlobDigest, Location, PackIndex, PackIndexError};
use kbf_server::state_store::Indexes;
use kbf_testkit::database::{ddl, server_url};
use postgres::{Client, NoTls};

use super::{Database, NonZeroU32, flags, pack, test_database};

/// The reads of the burst on each index, beside the read that holds its connection.
const BURST: usize = 8;

/// How many times a step asks again for the event it waits for, a hundredth of a second apart,
/// before the test fails naming the event: far more than any of them takes.
const POLLS: u32 = 6000;

/// The key of the pack the first index records, which holds the blob every read asks for.
const KEY: &str = "cas/f/fe1/9/1";

/// A login role of its own on the test server, dropped with this guard. The database whose
/// grants name it must be dropped first ([`Rig`]).
struct Role {
    server: String,
    name: String,
}

impl Role {
    /// A new login role with a password, named after this process and the test.
    fn new() -> Role {
        let server = server_url();
        let name = format!("kbf_refused_{}", std::process::id());
        let gone = format!("DROP ROLE IF EXISTS {name}");
        // One left by an earlier run of this process id that could not drop it.
        ddl(&server, &gone).expect("the test server drops a role left behind");
        let made = format!("CREATE ROLE {name} LOGIN PASSWORD 'refused'");
        ddl(&server, &made).expect("the test server makes the role");
        Role { server, name }
    }
}

impl Drop for Role {
    /// Best effort: a role left behind is only clutter on a throwaway server.
    fn drop(&mut self) {
        let _ = ddl(&self.server, &format!("DROP ROLE IF EXISTS {}", self.name));
    }
}

/// The test's database and its role, dropped in that order (fields drop in the order they are
/// declared).
struct Rig {
    db: Database,
    role: Role,
}

/// `url` with the user and password of `role` in place of its own.
fn as_role(url: &str, role: &Role) -> String {
    let (scheme, rest) = url.split_once("://").expect("a postgres:// URL");
    let at_host = rest.split_once('@').map_or(rest, |(_, host)| host);
    format!("{scheme}://{}:refused@{at_host}", role.name)
}

/// A digest of its own for the read `n` of a burst: a lookup that asks what no other asks, so
/// that none takes the answer of another and every one needs a connection.
fn digest(n: usize) -> BlobDigest {
    let mut hash = [0xa0; 32];
    hash[..8].copy_from_slice(&u64::try_from(n).expect("small").to_be_bytes());
    BlobDigest { hash, size: 1 }
}

/// Polls `event` until it holds, failing the test naming `what` if it never does.
fn wait_for(what: &str, mut event: impl FnMut() -> bool) {
    for _ in 0..POLLS {
        if event() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("never happened: {what}");
}

type Read = JoinHandle<Result<Vec<Option<Location>>, PackIndexError>>;

/// A locate of `digests` on `index`, on a thread of its own.
fn read(index: &Indexes, digests: Vec<BlobDigest>) -> Read {
    let packs = index.packs.clone();
    thread::spawn(move || packs.locate(&digests))
}

/// How many of `reads` have ended.
fn ended(reads: &[Read]) -> usize {
    reads.iter().filter(|read| read.is_finished()).count()
}

/// Asserts that two frontends' pack indexes, opened with the default share of one frontend on a
/// server that has no connection left for them, serve a burst of reads on both while each
/// index's one connection is busy: every read is answered, none fails with the server's refusal
/// of a connection, and the first read on each finds the pack recorded.
#[test]
fn two_frontends_on_a_full_server_serve_a_burst_of_reads_without_a_refusal() {
    let Some(db) = Database::new(test_database) else {
        return;
    };
    let rig = Rig {
        db,
        role: Role::new(),
    };
    let (db, role) = (&rig.db, &rig.role);
    let mut admin = Client::connect(&db.url(), NoTls).expect("the superuser connects");
    admin
        .batch_execute(&format!(
            "GRANT USAGE ON SCHEMA kbf_state TO {r}; \
             GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA kbf_state TO {r}; \
             GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA kbf_state TO {r}",
            r = role.name
        ))
        .expect("the role may use the state schema");
    let url = as_role(&db.url(), role);
    let open = || {
        flags(&url, true)
            .server
            .open_indexes(NonZeroU32::MIN)
            .expect("opens with the default share")
            .expect("the indexes are open")
    };
    let first = open();
    let second = open();
    first.packs.record_pack(&pack(KEY)).expect("recorded");
    let digest_in_pack = pack(KEY).blobs[0].digest;
    let of_role = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE usename = '{}'",
        role.name
    );
    // The connection each start read the server's settings on is closed; the server lists it
    // until its backend has gone, so the count is waited for.
    wait_for(
        "each index holding the one connection it opened with",
        || {
            let held: i64 = admin.query_one(&of_role, &[]).expect("counted").get(0);
            held == 2
        },
    );
    // The server is now full for the role: its next connection is refused.
    admin
        .batch_execute(&format!("ALTER ROLE {} CONNECTION LIMIT 2", role.name))
        .expect("the limit is set");

    let mut locker = Client::connect(&db.url(), NoTls).expect("the superuser connects");
    let mut lock = locker.transaction().expect("begins");
    lock.batch_execute("LOCK TABLE kbf_state.blob IN ACCESS EXCLUSIVE MODE")
        .expect("locked");
    let holders = [
        read(&first, vec![digest_in_pack]),
        read(&second, vec![digest_in_pack]),
    ];
    let on_lock = format!("{of_role} AND wait_event_type = 'Lock'");
    wait_for("both first reads waiting on the lock", || {
        let waiting: i64 = admin.query_one(&on_lock, &[]).expect("counted").get(0);
        waiting == 2
    });
    let bursts: Vec<Vec<Read>> = [&first, &second]
        .iter()
        .enumerate()
        .map(|(i, index)| {
            (0..BURST)
                .map(|n| read(index, vec![digest(i * BURST + n)]))
                .collect()
        })
        .collect();
    for (index, burst) in [&first, &second].iter().zip(&bursts) {
        wait_for("every read of the burst ended or waiting in line", || {
            let waiting = index.packs.queue_stats().expect("a line").waiting;
            ended(burst) + waiting >= BURST
        });
    }
    lock.commit().expect("the lock is let go");

    for holder in holders {
        let found = holder.join().expect("the read ran").expect("answered");
        assert_eq!(found[0].as_ref().map(|at| at.pack_key.as_str()), Some(KEY));
    }
    let answers: Vec<_> = bursts
        .into_iter()
        .flatten()
        .map(|read| read.join().expect("the read ran"))
        .collect();
    let failed: Vec<String> = answers
        .iter()
        .filter_map(|answer| answer.as_ref().err().map(ToString::to_string))
        .collect();
    assert_eq!(failed, Vec::<String>::new(), "no read of the burst fails");
    for index in [&first, &second] {
        let stats = index.packs.queue_stats().expect("a line");
        assert!(
            stats.refused >= 1,
            "the server refused the index: {stats:?}"
        );
    }
    assert!(
        answers
            .iter()
            .all(|answer| answer.as_ref().is_ok_and(|found| found == &vec![None]))
    );
    drop((first, second, admin, locker));
    drop(rig);
}

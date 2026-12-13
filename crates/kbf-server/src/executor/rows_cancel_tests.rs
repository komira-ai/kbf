//! Who runs an operation, as the store has it, and the record of a frontend's cancel of its job
//! (`exec/cancel/`), over the in-memory store of the state crate.

use std::sync::atomic::Ordering;

use kbf_state::ManualClock;

use super::cancel::{CANCEL_PREFIX, cancel_key};
use super::*;
use crate::executor::tests::{Faulty, locked};

struct Env {
    clock: Arc<ManualClock>,
    store: Arc<Faulty>,
}

fn env() -> Env {
    let clock = Arc::new(ManualClock::default());
    let store = Arc::new(Faulty::new(Arc::clone(&clock)));
    Env { clock, store }
}

impl Env {
    fn rows(&self, instance: &str) -> Rows {
        Rows::new(self.store.clone() as Arc<dyn Store>, instance)
    }

    fn raw(&self, key: &str) -> Option<Vec<u8>> {
        self.store
            .inner
            .get(key)
            .expect("a read")
            .map(|row| row.value)
    }

    fn put(&self, key: &str, value: &[u8]) {
        self.store
            .inner
            .txn(Txn::new().put(key, value.to_vec(), Cond::Any))
            .expect("a write")
            .expect("no conflict");
    }
}

const OP: OperationId = OperationId(7);
const JOB: &str = "k0-7-0";
const RETENTION: Duration = Duration::from_secs(60);

fn action() -> ActionKey {
    ActionKey {
        instance: "main".to_owned(),
        action: Digest::new(DigestFunction::Sha256, [7; 32], 4096),
    }
}

fn row() -> OpRow {
    let key = action();
    OpRow {
        owner: String::new(),
        instance: key.instance,
        hash: key.action.hash_hex(),
        size: key.action.size_bytes,
        attempt: 0,
        job: JOB.to_owned(),
        key: Some("cas/b/7-0/aa".to_owned()),
        whole_machine: false,
        tree: None,
        class: None,
    }
}

fn cancelled() -> Finished {
    Finished::Failed(kbf_proto::google::rpc::Status {
        code: tonic::Code::Cancelled as i32,
        message: "the operation was cancelled".to_owned(),
        details: Vec::new(),
    })
}

fn conflict(key: String) -> RowsError {
    RowsError::Conflict { key }
}

/// Catches a process that takes an operation another took up for its own, or one it runs for
/// another's: the row's owner runs it, no other process does; with neither row nor answer the
/// process that asks runs it (no row was written, so no one could take it up), and once
/// another process answered it, no one does.
#[test]
fn runs_here_is_the_rows_owner_or_no_row_and_no_answer() {
    let env = env();
    let (a, b) = (env.rows("p-a"), env.rows("p-b"));
    assert_eq!(a.runs_here(OP), Ok(true), "no row, no answer");
    a.put_op(OP, &row()).expect("a's row");
    assert_eq!(a.runs_here(OP), Ok(true));
    assert_eq!(b.runs_here(OP), Ok(false));
    b.finish(OP, &action(), &cancelled(), RETENTION)
        .expect_err("b does not own the row");
    a.finish(OP, &action(), &cancelled(), RETENTION)
        .expect("answered");
    assert_eq!(a.runs_here(OP), Ok(false), "answered");
    assert_eq!(b.runs_here(OP), Ok(false));
}

/// Catches a row of a later release, or a store that fails, taken as this process's: a row of
/// a version this build does not know is another's; a corrupt row and a failed read are errors.
#[test]
fn runs_here_refuses_an_unknown_corrupt_or_unread_row() {
    let env = env();
    let rows = env.rows("p-a");
    env.put(&op_key(OP), &[9, b'{']);
    assert_eq!(rows.runs_here(OP), Ok(false), "a later release's row");
    env.put(&op_key(OP), &[VERSION, b'{']);
    assert!(matches!(
        rows.runs_here(OP),
        Err(RowsError::Corrupt { key, .. }) if key == op_key(OP)
    ));
    env.store.reads_fail.store(true, Ordering::SeqCst);
    assert!(matches!(rows.runs_here(OP), Err(RowsError::Store(_))));
}

/// Catches a cancel not recorded, recorded for the wrong job, or kept too briefly for the process
/// that takes the operation up to read it: the owner's record names the job it cancels, and no
/// other job or operation; it is kept for the retention, at least ten minutes, and then expires.
#[test]
fn the_owners_record_names_its_job_for_at_least_ten_minutes() {
    let env = env();
    let (a, b) = (env.rows("p-a"), env.rows("p-b"));
    a.put_op(OP, &row()).expect("a's row");
    assert_eq!(
        b.cancelled_by_kbf(OP, JOB),
        Ok(false),
        "nothing recorded yet"
    );
    a.mark_cancelled(OP, JOB, RETENTION).expect("recorded");
    let mut value = vec![1];
    value.extend(JOB.as_bytes());
    assert_eq!(env.raw(&cancel_key(OP)), Some(value));
    assert_eq!(cancel_key(OP), format!("{CANCEL_PREFIX}0000000000000007"));
    assert_eq!(b.cancelled_by_kbf(OP, JOB), Ok(true));
    assert_eq!(b.cancelled_by_kbf(OP, "k0-7-1"), Ok(false), "another job");
    assert_eq!(b.cancelled_by_kbf(OperationId(8), JOB), Ok(false));
    assert_eq!(
        b.op(OP).expect("read"),
        Some(OpRow {
            owner: "p-a".to_owned(),
            ..row()
        }),
        "the operation's row is left as it was"
    );

    // The fake store's clock also moves by the time of each sync, a few milliseconds a write:
    // the bound is checked a second either side.
    env.clock.advance(DONE_FLOOR - Duration::from_secs(1));
    assert_eq!(b.cancelled_by_kbf(OP, JOB), Ok(true));
    env.clock.advance(Duration::from_secs(1));
    assert_eq!(b.cancelled_by_kbf(OP, JOB), Ok(false), "expired");
}

/// Catches a record of a later release, or of another shape, read as this one's: a version
/// byte this build does not know, and an empty value, record no cancel; a failed read is an
/// error.
#[test]
fn a_record_of_an_unknown_version_records_no_cancel() {
    let env = env();
    let rows = env.rows("p-b");
    let mut later = vec![2];
    later.extend(JOB.as_bytes());
    env.put(&cancel_key(OP), &later);
    assert_eq!(rows.cancelled_by_kbf(OP, JOB), Ok(false));
    env.put(&cancel_key(OP), &[]);
    assert_eq!(rows.cancelled_by_kbf(OP, JOB), Ok(false));
    env.store.reads_fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        rows.cancelled_by_kbf(OP, JOB),
        Err(RowsError::Store(_))
    ));
}

/// Catches a process that records, and so goes on to cancel, the job of an operation another
/// process runs: a row another process owns, or one of a version this build does not know, is
/// a conflict, and nothing is written.
#[test]
fn a_process_that_does_not_own_the_row_records_nothing() {
    let env = env();
    let (a, b) = (env.rows("p-a"), env.rows("p-b"));
    a.put_op(OP, &row()).expect("a's row");
    assert_eq!(
        b.mark_cancelled(OP, JOB, RETENTION),
        Err(conflict(op_key(OP)))
    );
    env.put(&op_key(OP), &[9, b'{']);
    assert_eq!(
        a.mark_cancelled(OP, JOB, RETENTION),
        Err(conflict(op_key(OP)))
    );
    assert_eq!(env.raw(&cancel_key(OP)), None);
}

/// Catches the record written over a take-up that landed after the owner read its row: the
/// write holds to the version read, so a write of the row in between (another process's claim)
/// fails it, and nothing is recorded.
#[test]
fn a_take_up_between_the_read_and_the_record_wins() {
    let env = env();
    let a = env.rows("p-a");
    a.put_op(OP, &row()).expect("a's row");
    *locked(&env.store.race) = Some(op_key(OP));
    let marked = a.mark_cancelled(OP, JOB, RETENTION);
    *locked(&env.store.race) = None;
    assert_eq!(marked, Err(conflict(op_key(OP))));
    assert_eq!(env.raw(&cancel_key(OP)), None);
}

/// Catches an answered operation whose job is still cancelled from here, and a record written
/// for an operation no other process can take up: with no row, an answer in the store is a
/// conflict, and no answer means nothing is written and the cancel goes on.
#[test]
fn with_no_row_an_answer_is_a_conflict_and_none_records_nothing() {
    let env = env();
    let (a, b) = (env.rows("p-a"), env.rows("p-b"));
    assert_eq!(a.mark_cancelled(OP, JOB, RETENTION), Ok(()));
    assert_eq!(env.raw(&cancel_key(OP)), None);
    b.finish(OP, &action(), &cancelled(), RETENTION)
        .expect("answered with no row");
    assert_eq!(
        a.mark_cancelled(OP, JOB, RETENTION),
        Err(conflict(done_key(OP)))
    );
    assert_eq!(env.raw(&cancel_key(OP)), None);
}

/// Catches a failure of the store taken as a record written, or as no other process running the
/// operation: a failed read, a corrupt row, and a failed write are errors.
#[test]
fn a_store_that_fails_records_nothing_and_says_so() {
    let env = env();
    let a = env.rows("p-a");
    env.store.reads_fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        a.mark_cancelled(OP, JOB, RETENTION),
        Err(RowsError::Store(_))
    ));
    env.store.reads_fail.store(false, Ordering::SeqCst);
    a.put_op(OP, &row()).expect("a's row");
    env.store.writes_fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        a.mark_cancelled(OP, JOB, RETENTION),
        Err(RowsError::Store(_))
    ));
    env.store.writes_fail.store(false, Ordering::SeqCst);
    env.put(&op_key(OP), &[VERSION, b'{']);
    assert!(matches!(
        a.mark_cancelled(OP, JOB, RETENTION),
        Err(RowsError::Corrupt { .. })
    ));
    assert_eq!(env.raw(&cancel_key(OP)), None);
}

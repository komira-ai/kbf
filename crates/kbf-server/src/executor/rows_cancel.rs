//! Who runs an operation now, as the store has it, and the record that a frontend cancelled its
//! job: the `exec/cancel/` row ([`super`], "A cancel kbf made").

use std::time::Duration;

use kbf_state::{Cond, Txn};
use kbf_types::OperationId;

use super::{DONE_FLOOR, Rows, RowsError, decode, done_key, op_key};

/// The prefix of the rows that name the job a frontend cancelled for an operation's callers:
/// `exec/cancel/<operation, 16 hex digits>`.
pub(crate) const CANCEL_PREFIX: &str = "exec/cancel/";

/// The version byte of an `exec/cancel/` value.
const CANCEL_VERSION: u8 = 1;

/// The key of `operation`'s `exec/cancel/` row.
pub(crate) fn cancel_key(operation: OperationId) -> String {
    format!("{CANCEL_PREFIX}{:016x}", operation.0)
}

impl Rows {
    /// Whether this process runs `operation`, as the store has it: its row names this process
    /// as the owner, or the store has neither its row nor its answer (no row was written, so no
    /// other process can have taken it up). False when another process owns the row, the row is
    /// of a version this build does not know, or another process answered the operation.
    ///
    /// # Errors
    /// The store cannot be read, or the row is not what it says.
    pub(crate) fn runs_here(&self, operation: OperationId) -> Result<bool, RowsError> {
        let key = op_key(operation);
        match self.store.get(&key)? {
            Some(found) => {
                Ok(decode(&key, &found.value)?.is_some_and(|row| row.owner == self.instance))
            }
            None => Ok(self.done(operation)?.is_none()),
        }
    }

    /// Writes, before this process cancels `job` of `operation` for the operation's callers, that
    /// it does: the operation's `exec/cancel/` row naming `job`, kept for `retention` (at least
    /// [`DONE_FLOOR`]), in one transaction that checks the operation's row is still this
    /// process's at the version read. With no row and no answer of the operation in the store,
    /// nothing is written: no other process can take the operation up.
    ///
    /// # Errors
    /// [`RowsError::Conflict`] when another process owns the operation's row, took it up since
    /// the read, or answered the operation: its job is that process's, not to be cancelled here;
    /// the store cannot be read or written, or the row is not what it says.
    pub(crate) fn mark_cancelled(
        &self,
        operation: OperationId,
        job: &str,
        retention: Duration,
    ) -> Result<(), RowsError> {
        let key = op_key(operation);
        let Some(found) = self.store.get(&key)? else {
            if self.done(operation)?.is_some() {
                return Err(RowsError::Conflict {
                    key: done_key(operation),
                });
            }
            return Ok(());
        };
        if !decode(&key, &found.value)?.is_some_and(|row| row.owner == self.instance) {
            return Err(RowsError::Conflict { key });
        }
        let mut value = vec![CANCEL_VERSION];
        value.extend(job.as_bytes());
        let ttl = retention.max(DONE_FLOOR);
        let txn = Txn::new().check(key, Cond::Version(found.version)).put_ttl(
            cancel_key(operation),
            value,
            ttl,
            Cond::Any,
        );
        self.commit(txn)
    }

    /// Whether a frontend cancelled `job` of `operation` for the operation's callers: the
    /// operation's `exec/cancel/` row names that job. A row of a version this build does not
    /// know, or one naming another job (an earlier attempt's), is no such record.
    ///
    /// # Errors
    /// The store cannot be read.
    pub(crate) fn cancelled_by_kbf(
        &self,
        operation: OperationId,
        job: &str,
    ) -> Result<bool, RowsError> {
        let found = self.store.get(&cancel_key(operation))?;
        Ok(found.is_some_and(|found| match found.value.split_first() {
            Some((&CANCEL_VERSION, named)) => named == job.as_bytes(),
            _ => false,
        }))
    }
}

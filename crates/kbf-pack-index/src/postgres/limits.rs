//! The state store server's limits on connections ([`ServerLimits`]), read from its settings
//! on a connection of its own, so that the pack index's pool can be opened at its share
//! ([`crate::share::Share`]).

use kbf_state::postgres::{ExtensionPool, PostgresConfig};

use super::failed;
use crate::PackIndexError;
use crate::share::ServerLimits;

/// The three settings, as numbers: `reserved_connections` is NULL on a server that has no such
/// setting (before 16), as `current_setting` answers for a name it does not know when told not
/// to fail.
const LIMITS: &str = "SELECT current_setting('max_connections')::int, \
                      current_setting('superuser_reserved_connections')::int, \
                      current_setting('reserved_connections', true)::int";

impl ServerLimits {
    /// The limits of the server `config` names, read on one connection of their own (opened under
    /// the store's checks, and closed before this returns).
    ///
    /// # Errors
    /// [`PackIndexError::Store`] when the server cannot be reached, refuses the schema, or does not
    /// answer the query.
    pub fn read(config: &PostgresConfig) -> Result<ServerLimits, PackIndexError> {
        let pool = ExtensionPool::open(&config.clone().with_max_connections(1))?;
        let mut loan = pool.checkout()?;
        let row = loan.conn().query_one(LIMITS, &[]).map_err(failed)?;
        Ok(ServerLimits::from_settings(
            row.get(0),
            row.get(1),
            row.get(2),
        ))
    }
}

//! How many connections the pack index of a frontend has ([`Share`]), and the settings of the
//! state store's server it is worked out from ([`ServerLimits`]).
//!
//! Today the index keeps the state store's default pool of eight connections whatever the
//! server allows: [`Share::of`] answers that.

use std::num::{NonZeroU32, NonZeroUsize};

/// The state store's default pool: the connections the index has today.
const TODAY: NonZeroUsize = NonZeroUsize::MIN.saturating_add(7);

/// The settings of the state store's server that bound how many connections it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimits {
    /// `max_connections`: the most connections the server takes at once.
    pub max_connections: u32,
    /// The connections it keeps for roles that may use them and a frontend's role may not:
    /// `superuser_reserved_connections`, plus `reserved_connections` where the server has it.
    pub reserved: u32,
}

/// The pack index's part of the server's connections, and the numbers it was worked out from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Share {
    /// What the server allows.
    pub server: ServerLimits,
    /// How many frontends share the server's connections.
    pub frontends: NonZeroU32,
    /// The connections each frontend's state store keeps in a pool of its own, outside the index.
    pub store: u32,
    /// The connections the index's calls take turns at.
    pub connections: NonZeroUsize,
}

impl Share {
    /// The index's part of the server's connections: today the state store's default pool.
    ///
    /// # Errors
    /// None today.
    pub fn of(
        server: ServerLimits,
        frontends: NonZeroU32,
        store: u32,
    ) -> Result<Share, ShareError> {
        Ok(Share {
            server,
            frontends,
            store,
            connections: TODAY,
        })
    }
}

/// The share left the pack index no connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the state store's server takes {} connections and reserves {} of them: shared among \
     {frontends} frontends that is {each} each, and the state store's own pool of {store} leaves \
     the pack index none (raise the server's max_connections, or share it among fewer frontends)",
    .server.max_connections,
    .server.reserved
)]
pub struct ShareError {
    /// What the server allows.
    pub server: ServerLimits,
    /// How many frontends share the server's connections.
    pub frontends: NonZeroU32,
    /// The connections each frontend's state store keeps in a pool of its own.
    pub store: u32,
    /// One frontend's part of the server's connections.
    pub each: u32,
}

#[cfg(test)]
#[path = "share_tests.rs"]
mod tests;

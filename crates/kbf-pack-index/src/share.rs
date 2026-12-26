//! How many connections the pack index of a frontend has ([`Share`]): its part of what the
//! state store's server allows, as the server's own settings say ([`ServerLimits`]), shared out
//! evenly among the frontends that use it.
//!
//! The server takes at most `max_connections` at once and keeps `superuser_reserved_connections`
//! of them, and `reserved_connections` too on a server that has the setting (16 and later), for
//! roles a frontend does not log in as. What is left is shared evenly among the frontends of the
//! database, and a frontend's part holds its state store's own pool first; the rest is the pack
//! index's ([`Share::of`]). A part that leaves the index no connection is refused
//! ([`ShareError`]), with the numbers it was worked out from.

use std::num::{NonZeroU32, NonZeroUsize};

/// The settings of the state store's server that bound how many connections it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimits {
    /// `max_connections`: the most connections the server takes at once.
    pub max_connections: u32,
    /// The connections it keeps for roles that may use them and a frontend's role may not:
    /// `superuser_reserved_connections`, plus `reserved_connections` where the server has it.
    pub reserved: u32,
}

impl ServerLimits {
    /// The limits of a server whose settings are `max_connections`,
    /// `superuser_reserved_connections` and `reserved_connections` (`None` on a server that has
    /// no such setting, which reserves none that way). A negative setting counts as 0.
    #[must_use]
    pub fn from_settings(
        max_connections: i32,
        superuser_reserved: i32,
        reserved: Option<i32>,
    ) -> ServerLimits {
        let count = |setting: i32| u32::try_from(setting).unwrap_or(0);
        ServerLimits {
            max_connections: count(max_connections),
            reserved: count(superuser_reserved).saturating_add(reserved.map_or(0, count)),
        }
    }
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
    /// The index's part of the server's connections: what the server allows less what it
    /// reserves, divided evenly among `frontends` (rounded down), less the `store` connections
    /// of the frontend's state store.
    ///
    /// # Errors
    /// [`ShareError`] when that leaves the index no connection.
    pub fn of(
        server: ServerLimits,
        frontends: NonZeroU32,
        store: u32,
    ) -> Result<Share, ShareError> {
        let each = server.max_connections.saturating_sub(server.reserved) / frontends.get();
        let left = usize::try_from(each.saturating_sub(store)).unwrap_or(usize::MAX);
        match NonZeroUsize::new(left) {
            Some(connections) => Ok(Share {
                server,
                frontends,
                store,
                connections,
            }),
            None => Err(ShareError {
                server,
                frontends,
                store,
                each,
            }),
        }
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

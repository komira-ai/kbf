//! The pack index's part of the state store server's connections, worked out from stand-in
//! server settings.

use std::num::{NonZeroU32, NonZeroUsize};

use super::{ServerLimits, Share, ShareError};

fn frontends(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("not zero")
}

fn connections(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("not zero")
}

/// Asserts that the index's connections follow the server's `max_connections` and not a fixed
/// pool: 100 less 3 reserved, shared by two frontends, is 48 each, and the state store's own
/// pool of 8 leaves the index 40; a server of 200 leaves it 90; and one frontend alone on the
/// first server gets 89. The share keeps the numbers it was worked out from.
#[test]
fn the_index_connections_follow_the_servers_max_connections() {
    let server = ServerLimits {
        max_connections: 100,
        reserved: 3,
    };

    let share = Share::of(server, frontends(2), 8).expect("room for the index");

    assert_eq!(
        share,
        Share {
            server,
            frontends: frontends(2),
            store: 8,
            connections: connections(40),
        }
    );
    let bigger = ServerLimits {
        max_connections: 200,
        reserved: 3,
    };
    let share = Share::of(bigger, frontends(2), 8).expect("room for the index");
    assert_eq!(share.connections, connections(90));
    let alone = Share::of(server, frontends(1), 8).expect("room for the index");
    assert_eq!(alone.connections, connections(89));
}

/// Asserts that a share that leaves the index no connection is refused with the numbers it was
/// worked out from, in a message that says which to change: 20 less 3 reserved shared by two
/// frontends is 8 each, which the state store's pool of 8 takes whole; a server that reserves
/// more than it has leaves none at all. One connection more on the server leaves the index one.
#[test]
fn a_share_that_leaves_the_index_none_is_refused_with_its_numbers() {
    let server = ServerLimits {
        max_connections: 20,
        reserved: 3,
    };

    let refused = Share::of(server, frontends(2), 8).expect_err("none left for the index");

    assert_eq!(
        refused,
        ShareError {
            server,
            frontends: frontends(2),
            store: 8,
            each: 8,
        }
    );
    assert_eq!(
        refused.to_string(),
        "the state store's server takes 20 connections and reserves 3 of them: shared among 2 \
         frontends that is 8 each, and the state store's own pool of 8 leaves the pack index \
         none (raise the server's max_connections, or share it among fewer frontends)"
    );
    let all_reserved = ServerLimits {
        max_connections: 3,
        reserved: 5,
    };
    let refused = Share::of(all_reserved, frontends(1), 0).expect_err("nothing to share");
    assert_eq!(refused.each, 0);
    let one_more = ServerLimits {
        max_connections: 21,
        reserved: 3,
    };
    let share = Share::of(one_more, frontends(2), 8).expect("one left for the index");
    assert_eq!(share.connections, connections(1));
}

/// Asserts that the server's settings become its limits: `max_connections` as it is, and as
/// reserved `superuser_reserved_connections` plus `reserved_connections`, or plus nothing on a
/// server that has no such setting; a negative setting counts as none.
#[test]
fn the_servers_settings_become_its_limits() {
    let limits = ServerLimits::from_settings;
    let expect = |max_connections, reserved| ServerLimits {
        max_connections,
        reserved,
    };
    assert_eq!(limits(100, 3, Some(2)), expect(100, 5));
    assert_eq!(limits(100, 3, None), expect(100, 3));
    assert_eq!(limits(100, 3, Some(0)), expect(100, 3));
    assert_eq!(limits(-1, -3, Some(-2)), expect(0, 0));
    assert_eq!(limits(i32::MAX, 0, None), expect(2_147_483_647, 0));
}

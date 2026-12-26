//! `--state-store-frontends`: how many frontends share the server of a Postgres state store,
//! which each frontend's pack index takes its part of the connections of
//! ([`kbf_pack_index::share::Share`], opened by [`crate::Args::open_indexes`]).

use std::num::NonZeroU32;

use clap::{Arg, ArgMatches};

const ID: &str = "state_store_frontends";

/// The flag.
pub(super) fn args() -> [Arg; 1] {
    [Arg::new(ID)
        .long("state-store-frontends")
        .value_name("COUNT")
        .value_parser(clap::value_parser!(NonZeroU32))
        .default_value("1")
        .help(
            "How many frontends share the server of a Postgres `--state-store`: set it to the \
             most frontends on the database at once (a start-first roll's included), or more \
             to leave connections for the server's other clients. Each frontend's part is an \
             equal share of the connections the server allows (its max_connections less the \
             connections it reserves, read at start); its state store's own pool takes 8 of \
             them, and the pack index of `--pack-index` at most the rest: the index's calls \
             take turns at its connections in the order they come, and a call that finds every \
             one in use waits for one instead of failing. The index never holds more \
             connections than the server gives it: a connection the server refuses for having \
             too many, as when more frontends share it than counted here, makes the call wait \
             for one the index holds instead of failing. A part that leaves the pack index no \
             connection is refused at start. At least 1",
        )]
}

/// The count the flag in `m` gives.
pub(super) fn from_matches(m: &ArgMatches) -> NonZeroU32 {
    m.get_one::<NonZeroU32>(ID)
        .copied()
        .unwrap_or(NonZeroU32::MIN)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use crate::frontend::tests::parsed;

    /// Asserts that the flag counts one frontend when left out, takes any count from 1, and
    /// refuses 0 and what is not a count.
    #[test]
    fn the_flag_counts_one_frontend_unless_told_more() {
        let frontends = |more: &[&str]| parsed(more).map(|f| f.state_store_frontends);
        assert_eq!(frontends(&[]).expect("parses"), NonZeroU32::MIN);
        let two = frontends(&["--state-store-frontends=2"]).expect("parses");
        assert_eq!(two.get(), 2);
        for bad in ["0", "-1", "two", ""] {
            let flag = format!("--state-store-frontends={bad}");
            assert!(frontends(&[flag.as_str()]).is_err(), "{bad}");
        }
    }
}

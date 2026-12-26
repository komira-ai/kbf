//! `--state-store-frontends`, retired: a frontend's pack index has a pool of a fixed size
//! (`crate::state_store`), whatever the server allows, so nothing reads how many frontends share
//! the server. A `kbf.toml` or a unit written before still carries the flag, and a frontend that
//! refused it would not start after the upgrade: for one release it parses with any value, is
//! hidden from `--help`, does nothing, and logs one warning naming it when given.

use clap::{Arg, ArgMatches};

const ID: &str = "state_store_frontends";

/// The flag.
pub(super) fn args() -> [Arg; 1] {
    [Arg::new(ID)
        .long("state-store-frontends")
        .value_name("COUNT")
        .hide(true)
        .help(
            "Retired: no longer read, the pack index's pool has a fixed size. Accepted and \
             ignored for one release",
        )]
}

/// The value the flag in `m` was given, if it was.
pub(super) fn from_matches(m: &ArgMatches) -> Option<String> {
    m.get_one::<String>(ID).cloned()
}

/// The line logged at start when the flag was given (`given`).
pub(super) fn warning(given: Option<&str>) -> Option<String> {
    given.map(|_| {
        "--state-store-frontends is no longer read: the pack index's pool has a fixed size"
            .to_owned()
    })
}

/// Logs [`warning`], once at start.
pub(super) fn warn(given: Option<&str>) {
    if let Some(line) = warning(given) {
        tracing::warn!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::warning;
    use crate::frontend::tests::parsed;

    /// Asserts that the retired flag still parses, with any value an earlier release took and
    /// with one it would have refused, that left out it is not given, and that given it is named
    /// in the one warning the start logs, which says it is no longer read.
    #[test]
    fn the_retired_flag_parses_with_any_value_and_is_named_in_a_warning() {
        let given = |more: &[&str]| parsed(more).expect("parses").state_store_frontends;
        assert_eq!(given(&[]), None);
        assert_eq!(warning(None), None);
        for value in ["1", "8", "0", "two"] {
            let flag = format!("--state-store-frontends={value}");
            let found = given(&[flag.as_str()]);
            assert_eq!(found.as_deref(), Some(value));
            assert_eq!(
                warning(found.as_deref()).as_deref(),
                Some(
                    "--state-store-frontends is no longer read: the pack index's pool has a \
                     fixed size"
                )
            );
        }
    }
}

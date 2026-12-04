//! What a case that fails says: one line naming the contract the frontend broke, or the part of
//! the rig that could not be set up.

use std::fmt;

/// Why a case failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Fail(pub String);

impl Fail {
    /// A failure that says `why`.
    pub fn new(why: impl Into<String>) -> Self {
        Self(why.into())
    }
}

/// A case's result.
pub type Outcome<T = ()> = Result<T, Fail>;

/// `outcome`, a failure of it followed by `more` (what the case saw that explains it).
///
/// # Errors
/// The failure of `outcome`, with `more` after it.
pub fn adding<T>(outcome: Outcome<T>, more: &str) -> Outcome<T> {
    outcome.map_err(|f| Fail::new(format!("{f}{more}")))
}

/// Fails with `why` unless `ok`.
///
/// # Errors
/// `why`, when `ok` is false.
pub fn check(ok: bool, why: impl Into<String>) -> Outcome {
    if ok { Ok(()) } else { Err(Fail::new(why)) }
}

/// Fails unless `got` is `want`, saying `what` and both values.
///
/// # Errors
/// `what: got .., want ..`, when they differ.
pub fn check_eq<T: PartialEq + fmt::Debug>(got: &T, want: &T, what: &str) -> Outcome {
    check(got == want, format!("{what}: got {got:?}, want {want:?}"))
}

/// The value of a result or an option, or a failure that says what could not be had.
pub trait Ctx<T> {
    /// The value, or a [`Fail`] saying `what` (and the error, when there is one).
    ///
    /// # Errors
    /// `what: <error>`, or `what` alone for an empty option.
    fn ctx(self, what: &str) -> Outcome<T>;
}

impl<T, E: fmt::Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Outcome<T> {
        self.map_err(|e| Fail::new(format!("{what}: {e}")))
    }
}

impl<T> Ctx<T> for Option<T> {
    fn ctx(self, what: &str) -> Outcome<T> {
        self.ok_or_else(|| Fail::new(what))
    }
}

#[cfg(test)]
#[path = "fail_tests.rs"]
mod tests;

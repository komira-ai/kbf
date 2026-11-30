//! The token of the CI run whose build sent an Execute: the GitHub Actions OIDC token a CI job
//! puts in the [`RUN_TOKEN_HEADER`] header of its Buck2 build (`[buck2_re_client]
//! http_headers`). The front reads it and hands it on in the [`Submission`](crate::Submission)
//! unchecked; the executor verifies it and classes the build's jobs by the run it names
//! (`docs/design/direct-js.md`, "Job classes"). Nothing else in a request says what a build is:
//! a header or a platform property a pull request can write is never read for it.

use tonic::metadata::MetadataMap;

/// The header a build sends its CI run's token in. It is not an `x-kbf-` name: the farm's
/// proxy strips every one of those from what a client sends.
pub const RUN_TOKEN_HEADER: &str = "x-ci-oidc-token";

/// A run token as a request carried it: not verified, and never printed (its `Debug` is
/// `RunToken(..)`).
#[derive(Clone, PartialEq, Eq)]
pub struct RunToken(String);

impl std::fmt::Debug for RunToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunToken(..)")
    }
}

impl RunToken {
    /// The most bytes of a token that is read: a GitHub token is about one KiB, and the
    /// verifier refuses more than this anyway.
    pub const MAX_BYTES: usize = 8192;

    /// A token of `text`, as a test or a caller that read it elsewhere has it.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The token a request's `metadata` carries in [`RUN_TOKEN_HEADER`]: its value when there
    /// is exactly one, of visible ASCII and at most [`RunToken::MAX_BYTES`]. None for an absent
    /// header, a header given twice, or a value that cannot be a token; such a build's jobs are
    /// of the default class.
    #[must_use]
    pub fn of(metadata: &MetadataMap) -> Option<Self> {
        let mut values = metadata.get_all(RUN_TOKEN_HEADER).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return None;
        };
        let text = value.to_str().ok()?;
        let usable = !text.is_empty()
            && text.len() <= Self::MAX_BYTES
            && text.bytes().all(|b| b.is_ascii_graphic());
        usable.then(|| Self(text.to_owned()))
    }

    /// The token's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use tonic::metadata::{MetadataMap, MetadataValue};

    use super::{RUN_TOKEN_HEADER, RunToken};

    fn carrying(values: &[&str]) -> MetadataMap {
        let mut metadata = MetadataMap::new();
        for value in values {
            let value = MetadataValue::try_from(*value).expect("a header value");
            metadata.append(RUN_TOKEN_HEADER, value);
        }
        metadata
    }

    #[test]
    fn the_token_is_the_one_value_of_the_header() {
        let token = RunToken::of(&carrying(&["a.b.c"])).expect("a token");
        assert_eq!(token.as_str(), "a.b.c");
        assert_eq!(token, RunToken::new("a.b.c"));
    }

    #[test]
    fn no_header_one_given_twice_or_a_value_that_cannot_be_a_token_is_no_token() {
        assert_eq!(RunToken::of(&MetadataMap::new()), None);
        assert_eq!(RunToken::of(&carrying(&["a.b.c", "d.e.f"])), None);
        assert_eq!(RunToken::of(&carrying(&[""])), None);
        assert_eq!(RunToken::of(&carrying(&["a b"])), None);
        let longest = "a".repeat(RunToken::MAX_BYTES);
        assert!(RunToken::of(&carrying(&[longest.as_str()])).is_some());
        let over = "a".repeat(RunToken::MAX_BYTES + 1);
        assert_eq!(RunToken::of(&carrying(&[over.as_str()])), None);
        let mut opaque = MetadataMap::new();
        let bytes = MetadataValue::try_from(&b"\xffab"[..]).expect("an opaque value");
        opaque.insert(RUN_TOKEN_HEADER, bytes);
        assert_eq!(RunToken::of(&opaque), None);
    }

    #[test]
    fn a_token_never_prints() {
        assert_eq!(format!("{:?}", RunToken::new("secret")), "RunToken(..)");
    }
}

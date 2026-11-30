//! The verifier of a CI run's token, for classing the jobs of a build by its run.
//!
//! Buck2 sends the same token on every request of a build, and a build can last hours while
//! a GitHub token lives about five minutes. So this verifier does what [`super::Verifier`]
//! does not: it spends no `jti` (the same token is checked again on every request) and it
//! does not end a token at its `exp`; the token is taken as its run's for
//! [`RUN_WINDOW_SECS`] after its `iat`. It also does not decide who the run is: it returns
//! the claims the signature covers and the caller decides from them.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};

use super::config::MAX_LIFETIME_CEILING_SECS;
use super::{
    Clock, KeyCache, KeySource, LEEWAY_SECS, Refusal, audience_is, authentic, text, whole,
};

/// How long after its `iat` a run's token is still taken as its run's: six hours, the longest a
/// job on a GitHub-hosted runner may run, so a token outlives no job that could hold it.
pub const RUN_WINDOW_SECS: u64 = 6 * 3600;

/// What a verified run token says of its run. Every field is a claim the signature covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunClaims {
    /// The `repository` claim, `owner/name`.
    pub repository: String,
    /// The `repository_owner` claim.
    pub repository_owner: String,
    /// The `workflow_ref` claim: the run's top-level workflow,
    /// `<owner>/<repo>/.github/workflows/<file>@<ref>`.
    pub workflow_ref: String,
    /// The `ref` claim.
    pub git_ref: String,
    /// The `event_name` claim.
    pub event_name: String,
    /// The `runner_environment` claim.
    pub runner_environment: String,
}

/// Checks the token of a CI run: shape, key, signature, `iss`, `aud` and times, and nothing of
/// who the run is (the caller decides that from [`RunClaims`]). A token is not spent: the same
/// token is checked again on every request of its build.
pub struct RunVerifier {
    issuer: String,
    audience: String,
    keys: KeyCache,
    clock: Clock,
}

impl std::fmt::Debug for RunVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunVerifier")
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl RunVerifier {
    /// A verifier for tokens of `issuer` made for `audience`, reading keys from `source`
    /// (refetching for an unknown `kid` at most once per `refetch_interval`) and time from
    /// `clock`.
    #[must_use]
    pub fn new(
        issuer: impl Into<String>,
        audience: impl Into<String>,
        source: Arc<dyn KeySource>,
        refetch_interval: Duration,
        clock: Clock,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            audience: audience.into(),
            keys: KeyCache::new(source, refetch_interval),
            clock,
        }
    }

    /// Checks `token` and returns what it says of its run. The token is not spent.
    ///
    /// # Errors
    /// The first [`Refusal`] in the order of the rule set: the shape, the key and the
    /// signature, `iss`, `aud`, the times, then the claims of [`RunClaims`].
    pub async fn verify(&self, token: &str) -> Result<RunClaims, Refusal> {
        let now = (self.clock)();
        let parsed = authentic(token, &self.keys, now).await?;
        let claims = &parsed.claims;
        if text(claims, "iss")? != self.issuer {
            return Err(Refusal::Issuer);
        }
        if !audience_is(claims, &self.audience)? {
            return Err(Refusal::Audience);
        }
        Self::times(claims, now)?;
        let own = |name: &'static str| text(claims, name).map(str::to_owned);
        Ok(RunClaims {
            repository: own("repository")?,
            repository_owner: own("repository_owner")?,
            workflow_ref: own("workflow_ref")?,
            git_ref: own("ref")?,
            event_name: own("event_name")?,
            runner_environment: own("runner_environment")?,
        })
    }

    /// `iat`, `exp` and `nbf` against `now`. The end of the token is `iat` plus
    /// [`RUN_WINDOW_SECS`], not its `exp`: a build holds one token for its whole length, and
    /// the window is the longest a hosted job may run. `exp` is still read, and must be
    /// after `iat` by no more than the ceiling GitHub's tokens keep to.
    fn times(claims: &Map<String, Value>, now: u64) -> Result<(), Refusal> {
        let leeway = i64::try_from(LEEWAY_SECS).unwrap_or(60);
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        let (iat, exp) = (whole(claims, "iat")?, whole(claims, "exp")?);
        if let Some(nbf) = claims.get("nbf") {
            let nbf = nbf.as_i64().ok_or(Refusal::MissingClaim("nbf"))?;
            if nbf > now.saturating_add(leeway) {
                return Err(Refusal::NotYetValid);
            }
        }
        if iat > now.saturating_add(leeway) {
            return Err(Refusal::IssuedInFuture);
        }
        let ceiling = i64::try_from(MAX_LIFETIME_CEILING_SECS).unwrap_or(i64::MAX);
        if exp <= iat || exp.saturating_sub(iat) > ceiling {
            return Err(Refusal::Lifetime);
        }
        let window = i64::try_from(RUN_WINDOW_SECS).unwrap_or(i64::MAX);
        if now.saturating_sub(leeway) >= iat.saturating_add(window) {
            return Err(Refusal::Expired);
        }
        Ok(())
    }
}

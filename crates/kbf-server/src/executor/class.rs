//! Job classes: which of the job service's clients submits an operation's jobs, and so which
//! priority class the service gives them (`docs/design/direct-js.md`, "Job classes").
//!
//! The job service classes a job by the client that submitted it, from that client's
//! `[[client]]` entry, and by nothing a request says. So the executor holds one client per
//! class ([`JobClients`]), each with its own token file, and submits an operation's jobs with
//! the client of the operation's class. The class is decided once, when the operation opens,
//! from the token of the CI run whose build sent the Execute ([`RunToken`]): the token is
//! verified ([`RunVerifier`]: GitHub's signature, the issuer, the audience [`RUN_AUDIENCE`],
//! the times), and the class is [`class_of`] its claims. Nothing a pull request can write
//! decides it: a header, a label or a platform property is never read for it, and the claims a
//! pull request's run can get signed say `pull_request`.
//!
//! - A token that is absent, does not verify, or cannot be checked (GitHub's keys unreachable)
//!   is the default class. A class is never a reason to refuse an Execute.
//! - A class whose client is not configured is the default class too: the class an operation
//!   records is the one whose client submitted its jobs ([`JobClients::class_of`]).
//! - The class is written to the operation's row ([`OpRow::class`](super::rows::OpRow::class)),
//!   so a frontend that takes the operation up reads, cancels and lists its jobs with the
//!   client that owns them: the service shows a client only its own jobs.
//! - The class is not part of the join key (the instance and the action): an Execute that joins
//!   an operation already open for its action, from a build of another class, follows that
//!   operation's job, which keeps the class it was submitted with.

use std::sync::Arc;

use kbf_front::RunToken;
use kbf_job_client::Client;
use kbf_oidc::{RunClaims, RunVerifier};

/// The issuer of GitHub Actions' OIDC tokens.
pub const GITHUB_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// The audience a CI job asks GitHub for when it fetches the token its build sends. A token
/// made for another audience (a cloud's, the updater's) is not taken.
pub const RUN_AUDIENCE: &str = "kbf-job-class";

/// The owner of the repositories whose release runs are of the release class.
pub const RELEASE_OWNER: &str = "komira-ai";

/// The workflow file a release run runs.
pub const RELEASE_WORKFLOW: &str = "release.yml";

/// What the `ref` of a merge group's run starts with: GitHub's merge queue tests each group on a
/// temporary branch `gh-readonly-queue/<base branch>/...` of the repository.
pub const MERGE_QUEUE_REF_PREFIX: &str = "refs/heads/gh-readonly-queue/";

/// The class of an operation's jobs, from the least urgent. The names are the job service's
/// own (`class` of a `[[client]]` entry).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunClass {
    /// Anything that is not one of the others.
    #[default]
    Default,
    /// A pull request's check.
    PrCheck,
    /// A merge queue's check of a group of pull requests.
    MergeQueue,
    /// A release build.
    Release,
}

impl RunClass {
    /// Every class.
    pub const ALL: [Self; 4] = [
        Self::Default,
        Self::PrCheck,
        Self::MergeQueue,
        Self::Release,
    ];

    /// The class's name, as the job service and an operation's row spell it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::PrCheck => "pr-check",
            Self::MergeQueue => "merge-queue",
            Self::Release => "release",
        }
    }

    /// The class `name` names; `None` for a name no class has.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|class| class.name() == name)
    }
}

/// The class of the run `claims` describes:
///
/// - **release**: a run of `.github/workflows/release.yml` (the run's own workflow,
///   `workflow_ref`) of a repository of [`RELEASE_OWNER`], on `refs/heads/main` or a tag,
///   started by `push`, `workflow_dispatch` or `release`, on a GitHub-hosted runner;
/// - **merge-queue**: a run of any workflow of a repository of [`RELEASE_OWNER`] started by
///   `merge_group`, on a merge queue's branch (`ref` under [`MERGE_QUEUE_REF_PREFIX`]), on a
///   GitHub-hosted runner;
/// - **pr-check**: a run of a repository of [`RELEASE_OWNER`] started by `pull_request` or
///   `pull_request_target`;
/// - **default**: anything else.
#[must_use]
pub fn class_of(claims: &RunClaims) -> RunClass {
    let owned = claims.repository_owner == RELEASE_OWNER
        && claims
            .repository
            .split_once('/')
            .is_some_and(|(owner, name)| owner == RELEASE_OWNER && !name.is_empty());
    if !owned {
        return RunClass::Default;
    }
    let git_ref = claims.git_ref.as_str();
    let released_ref = git_ref == "refs/heads/main"
        || git_ref
            .strip_prefix("refs/tags/")
            .is_some_and(|tag| !tag.is_empty());
    let release_run = format!(
        "{}/.github/workflows/{RELEASE_WORKFLOW}@{git_ref}",
        claims.repository
    );
    let event = claims.event_name.as_str();
    if released_ref
        && claims.workflow_ref == release_run
        && matches!(event, "push" | "workflow_dispatch" | "release")
        && claims.runner_environment == "github-hosted"
    {
        return RunClass::Release;
    }
    let queue_ref = git_ref
        .strip_prefix(MERGE_QUEUE_REF_PREFIX)
        .is_some_and(|rest| !rest.is_empty());
    if event == "merge_group" && queue_ref && claims.runner_environment == "github-hosted" {
        return RunClass::MergeQueue;
    }
    if matches!(event, "pull_request" | "pull_request_target") {
        return RunClass::PrCheck;
    }
    RunClass::Default
}

/// The job service's clients, one per class that has its own credential; the default class's
/// is always there, and a class with none submits as the default.
#[derive(Clone, Debug)]
pub struct JobClients {
    default: Client,
    pr_check: Option<Client>,
    merge_queue: Option<Client>,
    release: Option<Client>,
    verifier: Option<Arc<RunVerifier>>,
}

impl From<Client> for JobClients {
    /// The default class's client alone: every job is of the default class, and no run token is
    /// verified.
    fn from(default: Client) -> Self {
        Self {
            default,
            pr_check: None,
            merge_queue: None,
            release: None,
            verifier: None,
        }
    }
}

impl JobClients {
    /// These clients, with `client` the one of `class` (for the default class, in place of the
    /// one given before).
    #[must_use]
    pub fn with(mut self, class: RunClass, client: Client) -> Self {
        match class {
            RunClass::Default => self.default = client,
            RunClass::PrCheck => self.pr_check = Some(client),
            RunClass::MergeQueue => self.merge_queue = Some(client),
            RunClass::Release => self.release = Some(client),
        }
        self
    }

    /// These clients, a build's run token checked by `verifier`.
    #[must_use]
    pub fn verifying(mut self, verifier: Arc<RunVerifier>) -> Self {
        self.verifier = Some(verifier);
        self
    }

    /// The client of `class`: its own, or the default class's when it has none.
    pub(crate) fn client(&self, class: RunClass) -> &Client {
        let own = match class {
            RunClass::Default => None,
            RunClass::PrCheck => self.pr_check.as_ref(),
            RunClass::MergeQueue => self.merge_queue.as_ref(),
            RunClass::Release => self.release.as_ref(),
        };
        own.unwrap_or(&self.default)
    }

    /// The classes that have a client of their own, the default first.
    pub(crate) fn classes(&self) -> Vec<RunClass> {
        let own = [
            (RunClass::PrCheck, self.pr_check.is_some()),
            (RunClass::MergeQueue, self.merge_queue.is_some()),
            (RunClass::Release, self.release.is_some()),
        ];
        let others = own.into_iter().filter(|(_, has)| *has).map(|(c, _)| c);
        std::iter::once(RunClass::Default).chain(others).collect()
    }

    /// The class an operation whose Execute carried `token` is submitted as: the class of the
    /// verified run ([`class_of`]) when that class has a client of its own, else the default.
    /// With no class but the default configured, or no verifier, nothing is verified.
    pub(crate) async fn class_of(&self, token: Option<&RunToken>) -> RunClass {
        let (Some(verifier), Some(token)) = (&self.verifier, token) else {
            return RunClass::Default;
        };
        if self.classes().len() == 1 {
            return RunClass::Default;
        }
        let class = match verifier.verify(token.as_str()).await {
            Ok(claims) => class_of(&claims),
            Err(refusal) => {
                tracing::debug!(
                    refusal = refusal.name(),
                    "a run token was refused: the default class"
                );
                return RunClass::Default;
            }
        };
        match self.classes().contains(&class) {
            true => class,
            false => RunClass::Default,
        }
    }
}

#[cfg(test)]
#[path = "class_tests.rs"]
pub(crate) mod tests;

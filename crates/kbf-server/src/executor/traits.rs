//! What the executor needs from the rest of the server, as the smallest seams it can say.
//!
//! Each trait has a real implementation, [`Front`](crate::executor::Front), which is built from
//! what the frontend owns: the packs, a CAS backend over the same packs, the key mint and the
//! preparation of a run. It maps this module's types to the frontend's one for one: the build id
//! of a run ([`build_id`](crate::executor::build_id)) for the run, a put directory the
//! mint issued for [`PackKey`], [`UntrustedLimits`] filled out with the frontend's own bounds for the
//! fields it does not have, and the frontend's reasons for [`RejectReason`]. The tests have fakes.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::executor::task::RunId;
use kbf_caps::Arch;
use kbf_front::{DecodedAction, HeldFinding, VmLease};
use kbf_proto::reapi::{ActionResult, Digest};

use crate::executor::base_check::BaseCheck;
use crate::executor::config::InputTree;
use crate::executor::mac::System;
use crate::executor::size_class::SizeClass;
use crate::executor::task::PackKey;

/// The bounds the frontend holds a pack an untrusted task wrote to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UntrustedLimits {
    /// The most bytes one pack holds.
    pub max_pack_bytes: u64,
    /// The most bytes one blob in it holds.
    pub max_blob_bytes: u64,
    /// The most records of a one-pass object.
    pub max_object_entries: usize,
    /// The most bytes of a one-pass object's manifest.
    pub max_object_manifest_bytes: u64,
    /// The bytes of a one-pass object's tail each record may account for.
    pub object_bytes_per_entry: u64,
}

/// Why a pack was refused. Every reason ends the run so that the operation runs again with a new key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    /// No object under the key.
    Missing,
    /// The key or its writer is not the one issued.
    WrongKey,
    /// The pack, its blob count, a blob or the manifest is over its cap.
    TooLarge,
    /// The footer or the records are not a pack.
    Malformed,
    /// A record's bytes do not hash to its digest.
    HashMismatch,
    /// The first record is not a manifest, or it names a digest the pack lacks.
    BadManifest,
    /// An output the manifest names is not in the pack.
    Incomplete,
    /// A key is as old as the longest it can be in use, or the janitor of `cas/b/` has claimed
    /// it for its delete: the pack is not read.
    Expired,
    /// The janitor of `cas/b/` has claimed a key of the run for its delete: the pack is not read.
    Claimed,
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "no object under the key",
            Self::WrongKey => "not the issued key",
            Self::TooLarge => "over a size cap",
            Self::Malformed => "not a pack",
            Self::HashMismatch => "a record does not hash to its digest",
            Self::BadManifest => "bad manifest",
            Self::Incomplete => "an output is missing",
            Self::Expired => "the key is too old to be ingested",
            Self::Claimed => "the key is claimed for deletion",
        })
    }
}

/// What the frontend made of the pack a task wrote.
#[derive(Clone, Debug)]
pub enum Ingested {
    /// The action ran. `result` is its result as the frontend rebuilt it from its own
    /// hashing, with every output in the CAS; `cached` says whether the frontend also wrote
    /// it to the action cache.
    Ran {
        /// The rebuilt result.
        result: Box<ActionResult>,
        /// Whether it went to the action cache.
        cached: bool,
    },
    /// The pack is not acceptable.
    Reject(RejectReason),
    /// The store could not be read; asking again may work.
    Unavailable(String),
}

/// Why a put directory was not issued, and whose to fix: the same run asked again gives the same
/// answer when it is refused, and may give another when the store was unavailable.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MintError {
    /// The job cannot be prepared as asked (an input missing or over budget, a digest that is
    /// not one, a run no key can carry): the caller's to fix, and settled as such.
    #[error("{0}")]
    Refused(String),
    /// The store could not answer: the operation runs again as its next attempt.
    #[error("{0}")]
    Unavailable(String),
    /// Input blobs the store no longer has, which the pack index said it held: the index forgot
    /// them, and the client is to upload them again.
    #[error("{} input blobs are missing", .0.len())]
    Missing(Vec<kbf_types::Digest>),
}

/// Issues, reads, verifies and commits what a task wrote. Called after a run ended with
/// the task tool's exit 0, and never with a lock held.
#[tonic::async_trait]
pub trait Ingest: Send + Sync {
    /// The put directory `run` may commit the run of `action` into, good for a run of `wall`.
    /// Issued by the same secret that [`ingest`](Self::ingest) verifies it with: a directory the
    /// ingest did not issue for this run and this action is refused there. Called once for a
    /// run. The run's input tree is named here too, as `tree` says, for [`Inputs::tree`], and
    /// may still be being written when the mint answers ([`Ingest::stored`]). `decoded` is the
    /// Action and Command the Execute that opened the operation decoded, when this process
    /// has them ([`kbf_front::Submission::decoded`]): the Action is then not read again.
    ///
    /// # Errors
    /// [`MintError`].
    async fn mint(
        &self,
        run: RunId,
        action: &Digest,
        wall: Duration,
        tree: InputTree,
        decoded: Option<&DecodedAction>,
    ) -> Result<PackKey, MintError>;

    /// Waits until the action tree [`Ingest::mint`] named for `run` is in the store. A mint
    /// hands out the tree's name as soon as it is known and writes the tree after it, so that
    /// the run's row is written while the tree is; the job is submitted only once this answers,
    /// since the job's host opens the tree as soon as the job is placed. Asked once for a run,
    /// after its mint; a run whose tree needed no
    /// writes, or that was never minted, is answered at once. By default every tree is in the
    /// store when its mint answers.
    ///
    /// # Errors
    /// [`MintError`]: a write of the tree failed, as the mint would have answered it.
    async fn stored(&self, run: RunId) -> Result<(), MintError> {
        let _ = run;
        Ok(())
    }

    /// What `key` holds, for `action`, run under `run`. Never trusts the pack.
    async fn ingest(
        &self,
        run: RunId,
        key: &PackKey,
        action: &Digest,
        limits: &UntrustedLimits,
    ) -> Ingested;

    /// The declared input of `action` that `result`, the result a run of it rebuilt with a nonzero
    /// exit code, says the action could not read because its host's file of it answered EIO: the
    /// path as the action's standard error names it, or `None`. A stopgap until the host reports
    /// such a failure itself (`input_failure`): the action's standard error must hold the
    /// compiler's own could-not-open line with the text of EIO for a path that is a file of the
    /// action's input root, and anything not read or not exactly so answers `None`. The default
    /// answers `None`.
    async fn unreadable_input(&self, action: &Digest, result: &ActionResult) -> Option<String> {
        let _ = (action, result);
        None
    }

    /// A job of `action` did not start because the store answered that it does not have
    /// `object`, an object of its tree: what the frontend's memos say of that object is dropped,
    /// the absence is told to the frontend's packs (which forget a pack only once the absence is
    /// confirmed), and the next [`Ingest::mint`] of `action` writes its tree checked against the
    /// store. Called before the operation's next attempt is prepared. The default keeps no such
    /// state.
    async fn lost(&self, action: &Digest, object: &LostObject) {
        let _ = (action, object);
    }

    /// The kbf base tree may have lost an object, for `why` ([`BaseCheck`]): the frontend checks
    /// every object of it against the store and writes each one the store lacks
    /// ([`crate::executor::base_check`]). Called before the operation's next attempt is
    /// prepared, after a job ended in a way a lost base object causes, and from the executor's
    /// own task every [`CHECK_EVERY`](crate::executor::base_check::CHECK_EVERY). The default
    /// checks nothing.
    async fn base_check(&self, why: BaseCheck) {
        let _ = why;
    }

    /// A job of `action` did not start because the host refused its tree list as not mountable
    /// through tierstore (`ListVersionUnsupported`: the list has no readable L2 sidecar, tierstore's
    /// `docs/design/fetch-cache-serve.md`, 3.5). The tree is not the action's fault and the job
    /// is not failed for it: the frontend takes its miss path, remembered per action. The first
    /// refusal drops the action's remembered trees so the next one is written again with its
    /// sidecar republished ([`MissPath::Republish`]); the next gives the action's jobs the tree as
    /// manifests, served by tierstore's file system with no mount provider
    /// ([`MissPath::Manifests`], read back by [`Ingest::input_tree`]). Called before the
    /// operation's next attempt is prepared. The default keeps no such state and answers
    /// [`MissPath::Manifests`].
    async fn list_refused(&self, action: &Digest) -> MissPath {
        let _ = action;
        MissPath::Manifests
    }

    /// Starts writing the action tree of `action` ahead of its run, while the Execute that
    /// decoded `decoded` still asks the store whether its inputs are held
    /// ([`kbf_front::Dispatch::start_tree`]): in the form its run will be minted in (a Mac's tree
    /// list, else [`Ingest::input_tree`] of `configured`). The next [`Ingest::mint`] of `action`
    /// in that form takes the write instead of collecting a closure and writing the tree itself,
    /// and its run waits for the write's last object as for its own ([`Ingest::stored`]). The
    /// tree is remembered for later runs only once every write succeeded and `finding` says the
    /// Execute found every input held. Must not block. The default starts nothing.
    fn start_tree(
        &self,
        action: &Digest,
        decoded: Arc<DecodedAction>,
        configured: InputTree,
        finding: HeldFinding,
    ) {
        let _ = (action, decoded, configured, finding);
    }

    /// The form the tree of the next run of `action` is written and mounted in: `configured`,
    /// unless the frontend's miss path ([`Ingest::list_refused`]) has taken the action's jobs to
    /// [`InputTree::Manifests`]. Asked once for a run, before [`Ingest::mint`]; the answer is
    /// the `tree` that mint is given and the form of the job's layer. By default `configured`.
    fn input_tree(&self, action: &Digest, configured: InputTree) -> InputTree {
        let _ = action;
        configured
    }
}

/// What the frontend did for an action whose tree list a host refused as not mountable
/// ([`Ingest::list_refused`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissPath {
    /// The action's tree is written again, checked against the store and with its L2 sidecar
    /// republished: the first refusal.
    Republish,
    /// The action's jobs get its tree as manifests, with no mount provider: the second refusal,
    /// and every one after.
    Manifests,
}

impl MissPath {
    /// Every step, in the order the metric lists them.
    pub(crate) const ALL: [Self; 2] = [Self::Republish, Self::Manifests];

    /// The `step` label of `kbf_executor_list_refused_total`.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Republish => "republish",
            Self::Manifests => "manifests",
        }
    }
}

/// An object of a job's tree the store answered it does not have, as the job's start failure
/// names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LostObject {
    /// A manifest of the tree, by its SHA-256: `cannot fetch manifest <sha256>: upstream 404`.
    Manifest([u8; 32]),
    /// The object a span of the tree is read from (a pack, or a large blob's object), by its
    /// key: `source missing: <key>`.
    Source(String),
}

/// What the executor reads of an action before it runs one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionFacts {
    /// The image to launch the job from, pinned by digest, without the `docker://` scheme: the
    /// kbf image, which keeps the task tool as its `ENTRYPOINT`.
    pub image: String,
    /// The action's timeout; `None` when it names none, and the executor applies its own.
    pub timeout: Option<Duration>,
    /// The system the action's platform asks for: a Linux host, or a Mac
    /// ([`crate::executor::mac`]).
    pub system: System,
    /// The architecture the action's platform names (`ISA`, `Arch` or `arch`), `None` if it
    /// names none: held against the hosts the executor's jobs of [`ActionFacts::system`] run on
    /// before the action is run ([`crate::executor::arch`]).
    pub arch: Option<Arch>,
    /// The VM the action's platform books (`kbf-lease=vm`, [`kbf_front::Lease::of`]): its guest
    /// image and size. `None` for every other lease.
    pub vm: Option<VmLease>,
    /// Whether the action's platform asks for the FUSE device (`fuse-device=true`,
    /// [`crate::executor::fuse`]): the job of a Linux action that does asks the job service for
    /// `Constraints.fuse_device`.
    pub fuse_device: bool,
    /// The class the job service sizes the action's job by, its target and whether it is a
    /// test, and the class of its kind, what runs, read from its `Command`
    /// ([`SizeClass::of_action`]).
    pub size_class: SizeClass,
}

/// Why the inputs of an action could not be had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputsError {
    /// The action cannot run here, whatever is tried again: an image that is not the
    /// served base. The caller's to fix.
    Invalid(String),
    /// The CAS could not be reached, or no tree was written for the run.
    Unavailable(String),
}

/// The CAS read of an action and the action tree of its run.
#[tonic::async_trait]
pub trait Inputs: Send + Sync {
    /// The facts of `action`: from `decoded`, the Action and Command the Execute that opened the
    /// operation decoded, when this process has them ([`kbf_front::Submission::decoded`]), and
    /// read from the CAS when it does not (an operation taken up from another process).
    ///
    /// # Errors
    /// [`InputsError`].
    async fn action(
        &self,
        action: &Digest,
        decoded: Option<&DecodedAction>,
    ) -> Result<ActionFacts, InputsError>;

    /// The action tree [`Ingest::mint`] named for the run of `run` that commits into a put
    /// directory, as it was asked to write it: with [`InputTree::Manifests`], its root
    /// manifest's digest, 64 lowercase hex digits; with [`InputTree::Provider`], the key of its
    /// tree list. Handed out once.
    ///
    /// # Errors
    /// [`InputsError`]; by default [`InputsError::Unavailable`], for inputs that write no tree.
    async fn tree(&self, run: RunId) -> Result<String, InputsError> {
        Err(InputsError::Unavailable(format!(
            "no input tree was written for {run}"
        )))
    }
}

#[cfg(test)]
#[path = "traits_tests.rs"]
mod tests;

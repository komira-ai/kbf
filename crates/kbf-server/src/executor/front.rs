//! The executor's seams, over what the frontend owns: [`Front`] implements [`Ingest`] and
//! [`Inputs`].
//!
//! - **A put directory** ([`FrontParts::put_dir`]): a run commits its objects into a directory
//!   the frontend mints for it. The preparation ([`RunPrepare`]) mints the run's put directory
//!   and collects its closure ([`RunPrepare::prepare_put_dir`]), and [`Ingest::mint`] names the
//!   action tree over the published base tree ([`TreeWriter::write_named`]) and parks its name,
//!   which [`Inputs::tree`] hands out once. The tree's writes go on, on a task of their own, after
//!   the mint answers: [`Ingest::stored`] waits for them, once for a run, and answers their
//!   failure as the mint would have. The run it is given is the executor run's build id
//!   ([`build_id`]), the same string the task tool is told with `--lease`. The ingest is
//!   [`kbf_front::ingest_put_dir_with`] of the directory, over the frontend's [`Packs`] and a
//!   [`Backend`] built over the same packs (the Action it reads to check the outputs may be a
//!   blob the frontend keeps in a pack). A run that cannot be prepared is the caller's
//!   ([`MintError::Refused`]) unless the store could not be read ([`MintError::Unavailable`]):
//!   see [`PrepareFault`].
//! - **A tree started ahead of its run** ([`Ingest::start_tree`], `front_early.rs`): an Execute
//!   that missed the action cache starts its tree's write while its input walk still asks
//!   whether the files are held. The closure is collected with no held check
//!   ([`RunPrepare::collect_unchecked`]) and the tree written as a mint writes it; the next mint
//!   of the action in that form takes the write and mints only the put directory, and
//!   [`Ingest::stored`] waits for the write as for its own. The tree is remembered only once
//!   every write succeeded and the Execute found every input held.
//! - **The action's facts** are read from the Action and the Command: those the Execute that
//!   opened the operation decoded ([`kbf_front::Submission::decoded`]), so the run reads neither
//!   from the CAS again, or, for an operation taken up from another process, read from the CAS.
//!   The closure of a run given the decoded Action does not read it either
//!   ([`RunPrepare::prepare_put_dir`]). The facts are the
//!   `container-image` platform property, which names the BASE environment the Command sees and
//!   must be, by digest, the base the executor serves (an action that names none uses it); and
//!   the timeout. The image a run is launched from is the kbf image, built from that base and
//!   set by the operator: it keeps its `ENTRYPOINT` (the task tool), so no action's image is
//!   launched and no entrypoint is looked for. The platform's system is read too (`OSFamily`
//!   or `os`, and a Mac's `os_version`), as `kbf-front` reads it: a Mac action
//!   becomes a Mac job ([`crate::executor::mac`]); the architecture it names (`ISA`, `Arch`),
//!   which the run holds against its hosts' ([`crate::executor::arch`]); and whether it asks for
//!   the FUSE device (`fuse-device=true`, [`crate::executor::fuse`]). On a frontend that serves
//!   arm64 Linux actions too ([`Front::with_arm64`], `--executor-arm64-base-image`), such an
//!   action's `container-image` is held to the arm64 base instead, and its tree is written over
//!   the arm64 base tree; the mint reads the action's facts (remembered) to tell.
//! - **Two caches, by digest**, so that a warm prepare does no store call (`front_cache.rs`).
//!   Each is bounded by its entries, the oldest going first. Both live and die with the `Front`
//!   and the base and kbf images it is pinned to. The action trees remembered are those of an
//!   action and a form ([`InputTree`]): the tree's name, good for
//!   [`kbf_front::action_tree::MEMO_TTL`] on the frontend's clock, since a tree names the pack
//!   spans and whole objects its files are held in, and the writer's own memo keeps a place for
//!   no longer than that. A tree is remembered once every write of it succeeded, never when it
//!   is only named. A hit skips the
//!   closure, the lookup of the places and every write; only the run's put directory is minted
//!   ([`RunPrepare::mint_put_dir`]). The facts remembered are those of an action's digest, which
//!   never expire: the Action, the Command and the platform they name are named by their
//!   digests, so what they say cannot change. Only facts that were had are remembered, from a
//!   read or from the Execute's decode alike.
//! - **The steps of a mint are timed** into the executor's `kbf_executor_step_seconds`
//!   ([`Front::with_metrics`]), labelled with the tree's form: the put directory, the closure's
//!   parts and the tree's name; and the stages of a tree's writes
//!   ([`kbf_front::action_tree::WriteStage`]: as manifests, its blobs, manifests and root; as a
//!   tree list, its blobs, the list and its sidecar), on the task that writes it; with each write
//!   of the manifests, the root or the list, by part, and the manifests a tree wrote, into
//!   [`crate::executor::tree_writes`]' families.
//! - **An object the store lost** ([`Ingest::lost`]): a job that did not start because the store
//!   does not have an object of its tree. The store is general-purpose, and its objects can
//!   vanish while the frontend's state names them, and a store can answer "not found" for a while
//!   for an object it holds. Before the next attempt, the action's remembered trees are dropped,
//!   the writer's memos drop what they say of the object ([`TreeWriter::lost_manifest`] for a
//!   manifest, [`TreeWriter::lost_pack`] for a pack a span is read from), the absence of a pack is
//!   told to the packs ([`Packs::absent`], which has the pack index forget it only once a second
//!   look some time after the first confirms it), and the action's next tree is written checked
//!   against the store ([`TreeWriter::write_checked`]): a pack forgotten has the run answered with
//!   its blobs missing ([`MintError::Missing`]), which the client uploads again, and a pack not
//!   yet confirmed lost is named again. An object neither memo nor
//!   the action's tree names is taken for one of the kbf base tree's, which the frontend checks
//!   and publishes again ([`PutDirParts::with_republish`], [`crate::executor::base_check`]), one
//!   check at a time.
//! - **The base tree checked** ([`Ingest::base_check`]): after a job ended in a way a lost object
//!   of the base tree causes, and every [`CHECK_EVERY`](crate::executor::base_check::CHECK_EVERY),
//!   the base tree's objects are checked against the store and each it lacks is written again
//!   ([`crate::executor::base_check`]).
//! - **A tree list a host refused** ([`Ingest::list_refused`], `front_miss.rs`): a job that did
//!   not start because the host's tierstore found no readable L2 sidecar for its tree list. The
//!   first time for an action, its remembered trees are dropped and its next tree list is written
//!   checked and with its sidecar republished ([`kbf_front::action_tree::ListingWrite`]); the
//!   second time, [`Ingest::input_tree`] gives the action's jobs [`InputTree::Manifests`], for as
//!   long as the memo keeps the action (bounded as the trees are).

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use futures::future::BoxFuture;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kbf_front::action_tree::NoTree;
use kbf_front::action_tree::{
    ActionTree, BaseTree, Listing, ListingWrite, MEMO_TTL, PutRetry, TreeWriter, WriteTimed,
};
use kbf_front::prepare_run::{
    ClosureError, KeptClosure, PrepareError as RunPrepError, PrepareFault, PrepareTook, PutDirPrep,
    PutDirRun,
};
use kbf_front::{Backend, DecodedAction, HeldFinding, IssuedPutDir, PackKeyMint, Packs};
use kbf_proto::reapi::{Action, ActionResult, Digest};
use kbf_types::{DigestFunction, ImageRef};
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::executor::base_check::{BaseCheck, BaseChecks};
use crate::executor::config::InputTree;
use crate::executor::front_cache::Bounded;
use crate::executor::metrics::Metrics;
use crate::executor::steps::Step;
use crate::executor::task::{PackKey, RunId, build_id};
use crate::executor::traits::{
    ActionFacts, Ingest, Ingested, InputsError, LostObject, MintError, MissPath, RejectReason,
    UntrustedLimits,
};

#[path = "front_early.rs"]
mod early;
#[path = "front_facts.rs"]
mod facts;
#[path = "front_miss.rs"]
mod miss;
#[path = "front_unreadable.rs"]
mod unreadable;
use miss::Misses;

/// The most action trees [`Front`] remembers.
const TREE_ENTRIES: usize = 100_000;

/// The most action facts [`Front`] remembers.
const FACTS_ENTRIES: usize = 100_000;

/// Why a run could not be prepared.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    /// The inputs are not all held, are over budget, or the wall is over the key ceiling.
    #[error("{0}")]
    Refused(String),
    /// The store could not answer.
    #[error("{0}")]
    Unavailable(String),
    /// A blob of the inputs is not held: the store lost it after the Execute found it held.
    #[error("{0} is not in the store")]
    Missing(kbf_types::Digest),
}

/// The frontend's preparation of a run: its put directory, and the closure of its inputs.
#[tonic::async_trait]
pub trait RunPrepare: Send + Sync {
    /// The run of `action` on `run`, started at `now`, which may take `wall`, that commits
    /// into a put directory: the directory and the closure its action tree is written from.
    /// Given `decoded`, `action`'s Action already decoded, the closure does not read it.
    ///
    /// # Errors
    /// [`PrepareError`].
    async fn prepare_put_dir(
        &self,
        run: &str,
        action: &kbf_types::Digest,
        decoded: Option<&Action>,
        now: SystemTime,
        wall: Duration,
    ) -> Result<PreparedPutDir, PrepareError>;

    /// The put directory of the run alone, for a run whose action tree is cached: no closure is
    /// collected. The same checks and errors as [`RunPrepare::prepare_put_dir`] without the
    /// closure.
    ///
    /// # Errors
    /// [`PrepareError`].
    async fn mint_put_dir(
        &self,
        run: &str,
        action: &kbf_types::Digest,
        now: SystemTime,
        wall: Duration,
    ) -> Result<MintedDir, PrepareError>;

    /// The closure of `action`, whose Action is `decoded`, with no put directory and no held
    /// check, for an action tree written while its Execute still checks its inputs
    /// ([`Ingest::start_tree`]). By default none: no tree is started ahead of its run.
    ///
    /// # Errors
    /// [`PrepareError`]; by default [`PrepareError::Refused`].
    async fn collect_unchecked(
        &self,
        action: &kbf_types::Digest,
        decoded: &Action,
    ) -> Result<(KeptClosure, PrepareTook), PrepareError> {
        let _ = (action, decoded);
        Err(PrepareError::Refused(
            "this preparation collects no closure ahead of its run".to_owned(),
        ))
    }
}

/// What the frontend's run preparation gives a run that commits into a put directory
/// (`PutDirRun` of `kbf_front::prepare_run`).
#[derive(Debug)]
pub struct PreparedPutDir {
    /// The put directory, `cas/b/<build>/<nonce>`.
    pub dir: String,
    /// The input closure, every `Directory` kept.
    pub kept: KeptClosure,
    /// The Unix second the directory's keys stop being good for the run at.
    pub not_after: u64,
    /// How long the parts of the closure's collection took.
    pub took: PrepareTook,
}

/// What the frontend's run preparation gives a run whose action tree is cached
/// (`MintedPutDir` of `kbf_front::prepare_run`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintedDir {
    /// The put directory, `cas/b/<build>/<nonce>`.
    pub dir: String,
    /// The Unix second the directory's keys stop being good for the run at.
    pub not_after: u64,
}

impl From<PrepareError> for MintError {
    fn from(error: PrepareError) -> Self {
        match error {
            PrepareError::Refused(why) => Self::Refused(why),
            PrepareError::Unavailable(why) => Self::Unavailable(why),
            PrepareError::Missing(digest) => Self::Missing(vec![digest]),
        }
    }
}

/// The frontend's real preparation, [`PutDirPrep`], as the executor asks for it.
#[tonic::async_trait]
impl RunPrepare for PutDirPrep {
    async fn prepare_put_dir(
        &self,
        run: &str,
        action: &kbf_types::Digest,
        decoded: Option<&Action>,
        now: SystemTime,
        wall: Duration,
    ) -> Result<PreparedPutDir, PrepareError> {
        PutDirPrep::prepare_put_dir(self, run, action, decoded, now, wall)
            .await
            .map(prepared_put_dir)
            .map_err(prepare_error)
    }

    async fn mint_put_dir(
        &self,
        run: &str,
        action: &kbf_types::Digest,
        now: SystemTime,
        wall: Duration,
    ) -> Result<MintedDir, PrepareError> {
        let minted = PutDirPrep::mint_put_dir(self, run, action, now, wall)
            .await
            .map_err(prepare_error)?;
        Ok(MintedDir {
            dir: minted.dir.dir().to_owned(),
            not_after: minted.not_after,
        })
    }

    async fn collect_unchecked(
        &self,
        action: &kbf_types::Digest,
        decoded: &Action,
    ) -> Result<(KeptClosure, PrepareTook), PrepareError> {
        let collected = PutDirPrep::collect_unchecked(self, action, decoded).await;
        collected.map_err(prepare_error)
    }
}

fn prepared_put_dir(run: PutDirRun) -> PreparedPutDir {
    PreparedPutDir {
        dir: run.dir.dir().to_owned(),
        kept: run.kept,
        not_after: run.not_after,
        took: run.took,
    }
}

fn prepare_error(error: RunPrepError) -> PrepareError {
    // The Execute found every input held, so a blob missing now is one the store lost since:
    // the client uploads it again, and its next Execute runs.
    if let RunPrepError::Closure(ClosureError::Missing { digest, .. }) = error {
        return PrepareError::Missing(digest);
    }
    let why = error.to_string();
    match error.fault() {
        PrepareFault::Unavailable => PrepareError::Unavailable(why),
        PrepareFault::Refused => PrepareError::Refused(why),
    }
}

/// What the preparation of task runs is made of: the mint and the preparation, both built from
/// the same secrets as the frontend's task flags. The frontend makes one from its
/// [`PutDirPrep`] ([`RunSource::of_put_dir`]); a test may start one with another preparation
/// ([`crate::frontend::start_frontend_with`]).
pub struct RunSource {
    /// The mint that issues the keys and verifies them in the ingest.
    pub mint: PackKeyMint,
    /// The preparation of a run's put directory.
    pub prepare: Arc<dyn RunPrepare>,
}

impl RunSource {
    /// The source over `prep`, which makes put directories: its own mint, so the ingest
    /// verifies the directories that were issued.
    #[must_use]
    pub fn of_put_dir(prep: &Arc<PutDirPrep>) -> Self {
        Self {
            mint: prep.mint().clone(),
            prepare: prep.clone(),
        }
    }
}

/// What a frontend builds the executor's seams from.
pub struct FrontParts {
    /// The frontend's packs.
    pub packs: Packs,
    /// The frontend's CAS, built over the same packs.
    pub backend: Backend,
    /// The mint that issued the put directories and verifies them.
    pub mint: PackKeyMint,
    /// The preparation of a run.
    pub prepare: Arc<dyn RunPrepare>,
    /// The base environment this executor serves, pinned by digest: the one image an action's
    /// `container-image` may name (an action that names none gets it).
    pub base_image: ImageRef,
    /// The kbf image, pinned by digest, built from [`FrontParts::base_image`]: the image the
    /// facts of every action name.
    pub kbf_image: ImageRef,
    /// How the action trees are written.
    pub put_dir: PutDirParts,
}

/// What a frontend that serves arm64 Linux actions too (`--executor-arm64-base-image`) holds for
/// them ([`Front::with_arm64`]).
#[derive(Clone, Debug)]
pub struct Arm64Base {
    /// The base environment an arm64 Linux action's `container-image` may name, pinned by
    /// digest, in place of [`FrontParts::base_image`].
    pub image: ImageRef,
    /// The arm64 kbf base tree their action trees are written over: set when the frontend has
    /// published it, before the executor is started.
    pub tree: Arc<OnceLock<BaseTree>>,
}

/// What the frontend writes the action trees of the runs' put directories with.
pub struct PutDirParts {
    /// The writer of the action trees, over the frontend's CAS and packs.
    pub writer: TreeWriter,
    /// The kbf base tree every action tree is written over: set when the frontend has published
    /// it, before the executor is started.
    pub base: Arc<OnceLock<BaseTree>>,
    /// What publishes the base tree again, set when the frontend has published it: called by
    /// each check of the base tree ([`Ingest::base_check`]), as when a job did not start for an
    /// object the store lost that is not one of the action tree's own.
    pub republish: Arc<OnceLock<Republish>>,
}

/// The publish of [`Republish`]: how many objects of the base tree the store lacked (each written
/// again), or why it could not publish.
type Publishing = BoxFuture<'static, Result<u64, String>>;

/// Publishes the kbf base tree again: checks each of its objects against the store and writes
/// each the store lacks, and says how many it wrote, or why it could not.
#[derive(Clone)]
pub struct Republish(Arc<dyn Fn() -> Publishing + Send + Sync>);

impl Republish {
    /// The publish `run` makes, each time it is called.
    pub fn new(run: impl Fn() -> Publishing + Send + Sync + 'static) -> Self {
        Self(Arc::new(run))
    }

    /// Publishes the base tree again: the objects the store lacked.
    pub(crate) async fn run(&self) -> Result<u64, String> {
        (self.0)().await
    }
}

impl std::fmt::Debug for Republish {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Republish")
    }
}

impl PutDirParts {
    /// The parts over `packs` and `backend`, writing over the base tree `base` will hold.
    #[must_use]
    pub fn new(packs: &Packs, backend: &Backend, base: Arc<OnceLock<BaseTree>>) -> Self {
        let clock: kbf_front::Clock = Arc::new(SystemTime::now);
        Self {
            writer: TreeWriter::new(Arc::new(backend.clone()), Arc::new(packs.clone()), clock)
                .with_sidecars(Arc::new(packs.sidecars())),
            base,
            republish: Arc::default(),
        }
    }

    /// These parts publishing the base tree again with what `republish` will hold.
    #[must_use]
    pub fn with_republish(mut self, republish: Arc<OnceLock<Republish>>) -> Self {
        self.republish = republish;
        self
    }

    /// These parts writing action trees with `retry`.
    #[must_use]
    pub fn with_put_retry(mut self, retry: PutRetry) -> Self {
        self.writer = self.writer.with_put_retry(retry);
        self
    }

    /// These parts with at most `slots` manifest writes open at once.
    #[must_use]
    pub fn with_write_slots(mut self, slots: usize) -> Self {
        self.writer = self.writer.with_write_slots(slots);
        self
    }
}

/// What [`Front`] holds of one run between [`Ingest::mint`] and [`Inputs::tree`].
struct Parked {
    /// The action tree of the run: its digest in hex, or its tree list's key.
    tree: String,
    /// When the directory's keys stop being good: the entry is dropped after.
    not_after: u64,
}

/// The writes of a run's action tree, between [`Ingest::mint`] and [`Ingest::stored`]: the task
/// that writes the tree, which ends with the writes' answer.
struct Pending {
    writes: JoinHandle<Result<(), MintError>>,
    /// When the directory's keys stop being good: the entry is dropped after, and the writes
    /// go on with no one waiting for them.
    not_after: u64,
}

/// The executor's seams over the frontend.
pub struct Front {
    packs: Packs,
    backend: Backend,
    mint: PackKeyMint,
    prepare: Arc<dyn RunPrepare>,
    base_image: ImageRef,
    kbf_image: ImageRef,
    /// The writer of the action trees, shared with the tasks that write them.
    writer: Arc<TreeWriter>,
    /// The kbf base tree every action tree is written over, but an arm64 Linux action's.
    base: Arc<OnceLock<BaseTree>>,
    /// The base image and tree of arm64 Linux actions, when this frontend serves them.
    arm64: Option<Arm64Base>,
    now: fn() -> SystemTime,
    parked: Mutex<BTreeMap<RunId, Parked>>,
    pending: Mutex<BTreeMap<RunId, Pending>>,
    /// The name of the action tree stored for an action in a form, and when it stops being
    /// good.
    trees: Arc<Mutex<Trees>>,
    /// The facts of an action, by the digest of its Action.
    facts: Mutex<Bounded<(String, i64), ActionFacts>>,
    /// Where the steps of a preparation are timed ([`Step`]).
    metrics: Arc<Metrics>,
    /// The actions whose next tree is written checked against the store: a job of theirs did
    /// not start for an object the store lost. Shared with the tasks that write the trees, which
    /// clear an action once its checked tree is stored.
    checked: Arc<Mutex<Bounded<kbf_types::Digest, ()>>>,
    /// The step of the miss path an action is on, after a host refused its tree list as not
    /// mountable ([`Ingest::list_refused`]).
    misses: Misses,
    /// The action trees started ahead of their runs ([`Ingest::start_tree`]), by action and form.
    earlies: early::Earlies,
    /// The id of the next of them.
    early_ids: AtomicU64,
    /// The checks of the base tree, one at a time ([`Ingest::base_check`]).
    base_checks: BaseChecks,
}

type Trees = Bounded<(kbf_types::Digest, InputTree), (String, SystemTime)>;

impl Front {
    /// The seams over `parts`.
    #[must_use]
    pub fn new(parts: FrontParts) -> Self {
        Self::with_clock(parts, SystemTime::now)
    }

    /// As [`Front::new`], reading the time from `now`.
    #[must_use]
    pub fn with_clock(parts: FrontParts, now: fn() -> SystemTime) -> Self {
        let FrontParts {
            packs,
            backend,
            mint,
            prepare,
            base_image,
            kbf_image,
            put_dir:
                PutDirParts {
                    writer,
                    base,
                    republish,
                },
        } = parts;
        Self {
            // The ingest judges the age of a key by the clock the keys are minted by.
            packs: packs.with_clock(Arc::new(now)),
            backend,
            mint,
            prepare,
            base_image,
            kbf_image,
            writer: Arc::new(writer),
            base,
            arm64: None,
            now,
            parked: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            trees: Arc::new(Mutex::new(Bounded::new(TREE_ENTRIES))),
            facts: Mutex::new(Bounded::new(FACTS_ENTRIES)),
            metrics: Arc::new(Metrics::default()),
            checked: Arc::new(Mutex::new(Bounded::new(TREE_ENTRIES))),
            misses: Mutex::new(Bounded::new(TREE_ENTRIES)),
            earlies: Arc::default(),
            early_ids: AtomicU64::new(0),
            base_checks: BaseChecks::new(republish),
        }
    }

    /// These seams timing the steps of each preparation into `metrics`: the executor's own, so
    /// that `GET /metrics` shows them beside the steps the executor times.
    #[must_use]
    pub fn with_metrics(self, metrics: Arc<Metrics>) -> Self {
        Self { metrics, ..self }
    }

    /// These seams serving arm64 Linux actions with `arm64` too: their `container-image` held
    /// to its image and their trees written over its tree. `None` serves none, as before.
    #[must_use]
    pub fn with_arm64(self, arm64: Option<Arm64Base>) -> Self {
        Self { arm64, ..self }
    }

    /// These seams remembering at most `trees` action trees and `facts` actions' facts.
    #[cfg(test)]
    fn with_bounds(self, trees: usize, facts: usize) -> Self {
        Self {
            trees: Arc::new(Mutex::new(Bounded::new(trees))),
            facts: Mutex::new(Bounded::new(facts)),
            ..self
        }
    }

    fn parked(&self) -> MutexGuard<'_, BTreeMap<RunId, Parked>> {
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending(&self) -> MutexGuard<'_, BTreeMap<RunId, Pending>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn trees(&self) -> MutexGuard<'_, Trees> {
        lock_trees(&self.trees)
    }

    fn facts(&self) -> MutexGuard<'_, Bounded<(String, i64), ActionFacts>> {
        self.facts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn checked(&self) -> MutexGuard<'_, Bounded<kbf_types::Digest, ()>> {
        self.checked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The name of the action tree remembered for `action` in `form`, if it is good at `now`.
    fn remembered_tree(
        &self,
        action: &kbf_types::Digest,
        form: InputTree,
        now: SystemTime,
    ) -> Option<String> {
        let (tree, expires) = self.trees().get(&(*action, form))?;
        (now < expires).then_some(tree)
    }

    /// The message `digest` is, read from the CAS.
    async fn read<T: prost::Message + Default>(
        &self,
        what: &str,
        digest: &kbf_types::Digest,
    ) -> Result<T, InputsError> {
        let bytes =
            self.backend.read_blob(digest).await.map_err(|e| {
                InputsError::Unavailable(format!("the {what} could not be read: {e}"))
            })?;
        T::decode(bytes)
            .map_err(|e| InputsError::Invalid(format!("the {what} does not decode: {e}")))
    }
}

/// `digest` as the CAS names it.
fn cas_digest(digest: &Digest) -> Result<kbf_types::Digest, String> {
    let size = u64::try_from(digest.size_bytes)
        .map_err(|_| format!("the digest {} has a negative size", digest.hash))?;
    kbf_types::Digest::parse(DigestFunction::Sha256, &format!("{}/{size}", digest.hash))
        .map_err(|e| e.to_string())
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[tonic::async_trait]
impl Ingest for Front {
    async fn mint(
        &self,
        run: RunId,
        action: &Digest,
        wall: Duration,
        tree: InputTree,
        decoded: Option<&DecodedAction>,
    ) -> Result<PackKey, MintError> {
        let base = self.base_for(action, decoded).await?;
        let action = cas_digest(action).map_err(MintError::Refused)?;
        let now = (self.now)();
        let decoded = decoded.map(|decoded| &decoded.action);
        self.mint_put_dir(run, (&action, decoded), (now, wall), (tree, base))
            .await
    }

    async fn stored(&self, run: RunId) -> Result<(), MintError> {
        let pending = self.pending().remove(&run);
        let Some(pending) = pending else {
            return Ok(());
        };
        pending.writes.await.unwrap_or_else(|_| Err(broke()))
    }

    async fn ingest(
        &self,
        run: RunId,
        key: &PackKey,
        action: &Digest,
        limits: &UntrustedLimits,
    ) -> Ingested {
        // The key is read first: a key that is not one issued is the wrong key, whatever the
        // action's digest.
        let Some(dir) = put_dir_of(key) else {
            return Ingested::Reject(RejectReason::WrongKey);
        };
        let action = match cas_digest(action) {
            Ok(action) => action,
            Err(why) => return Ingested::Unavailable(why),
        };
        let limits = kbf_front::UntrustedLimits {
            max_pack_bytes: limits.max_pack_bytes,
            max_blob_bytes: limits.max_blob_bytes,
            max_object_entries: limits.max_object_entries,
            max_object_manifest_bytes: limits.max_object_manifest_bytes,
            object_bytes_per_entry: limits.object_bytes_per_entry,
            ..kbf_front::UntrustedLimits::default()
        };
        let (packs, backend, mint) = (&self.packs, &self.backend, &self.mint);
        let writer = Some(&*self.writer);
        let ingest = kbf_front::ingest_put_dir_with;
        let build = build_id(run);
        let done = ingest(packs, backend, mint, &build, &dir, &action, &limits, writer).await;
        match done {
            kbf_front::Ingested::Ran { result, cached } => Ingested::Ran { result, cached },
            kbf_front::Ingested::Reject(why) => Ingested::Reject(reason(why)),
            kbf_front::Ingested::Unavailable(why) => Ingested::Unavailable(why.to_string()),
        }
    }

    async fn unreadable_input(&self, action: &Digest, result: &ActionResult) -> Option<String> {
        let action = cas_digest(action).ok()?;
        unreadable::unreadable_input(&self.backend, &action, result).await
    }

    async fn lost(&self, action: &Digest, object: &LostObject) {
        let Ok(action) = cas_digest(action) else {
            return;
        };
        let named_as = match object {
            LostObject::Manifest(sha) => super::outcome::hex(sha),
            LostObject::Source(key) => key.clone(),
        };
        let mut own = false;
        // Checked first, so no tree is started ahead of a run or remembered from one under way
        // from now on; then the writes under way are dropped, then the trees.
        self.checked().put(action, ());
        self.forget_early(&action);
        for form in [InputTree::Manifests, InputTree::Provider] {
            let tree = self.trees().remove(&(action, form));
            own |= tree.is_some_and(|(tree, _)| tree.ends_with(&named_as));
        }
        // The memos first, so the next attempt's tree names nothing they said of the object.
        let (named, loss) = match object {
            LostObject::Manifest(sha) => (self.writer.lost_manifest(sha), None),
            LostObject::Source(key) => {
                let named = self.writer.lost_pack(key);
                (named, Some(self.packs.absent(key, 0).await))
            }
        };
        tracing::warn!(%action, object = %named_as, named, own, ?loss, "the store answered an object of an action's tree absent: its next tree is written checked");
        if !named && !own {
            self.base_check(BaseCheck::Lost).await;
        }
    }

    async fn base_check(&self, why: BaseCheck) {
        self.base_checks.check(why, &self.metrics).await;
    }

    async fn list_refused(&self, action: &Digest) -> MissPath {
        // A digest the mint took is a digest here; one that is not has no tree of ours to redo.
        let Ok(action) = cas_digest(action) else {
            return MissPath::Manifests;
        };
        self.miss_step(&action)
    }

    fn input_tree(&self, action: &Digest, configured: InputTree) -> InputTree {
        match cas_digest(action) {
            Ok(action) => self.form_of(&action, configured),
            Err(_) => configured,
        }
    }

    fn start_tree(
        &self,
        action: &Digest,
        decoded: Arc<DecodedAction>,
        configured: InputTree,
        finding: HeldFinding,
    ) {
        self.start_early(action, decoded, configured, finding);
    }
}

/// The put directory the frontend issued, from its text `cas/b/<build>/<nonce>`.
fn put_dir_of(key: &PackKey) -> Option<IssuedPutDir> {
    let (build, nonce) = key.as_str().strip_prefix("cas/b/")?.split_once('/')?;
    IssuedPutDir::new(build, nonce).ok()
}

/// Refuses a put directory whose keys end before the run's wall time (`wall` from `now`) does.
fn lasts(not_after: u64, now: SystemTime, wall: Duration) -> Result<(), MintError> {
    let needed = seconds(now).saturating_add(wall.as_secs());
    match not_after < needed {
        true => Err(MintError::Refused(
            "the put directory's keys end before the run's wall time does".to_owned(),
        )),
        false => Ok(()),
    }
}

impl Front {
    /// [`Ingest::mint`]: the put directory of the run, and the action tree over the base tree
    /// `base` holds as `form` says (its manifests, or its tree list), named and parked for
    /// [`Inputs::tree`]; the tree's writes go on after the mint answers, parked for
    /// [`Ingest::stored`]. A tree its Execute started writing ahead of the run
    /// ([`Ingest::start_tree`]), or one remembered for the action in this form, is not written
    /// again: only the directory is minted, and the started write is parked as the run's own. The
    /// closure reads the Action unless it is `decoded`.
    async fn mint_put_dir(
        &self,
        run: RunId,
        (action, decoded): (&kbf_types::Digest, Option<&Action>),
        (now, wall): (SystemTime, Duration),
        (form, base): (InputTree, Arc<OnceLock<BaseTree>>),
    ) -> Result<PackKey, MintError> {
        // Before anything is read or minted: without the base no tree can be written.
        if base.get().is_none() {
            return Err(MintError::Unavailable(
                "the kbf base tree is not published: no action tree can be written".to_owned(),
            ));
        }
        let build = build_id(run);
        let prepare = &self.prepare;
        // Checked until a checked tree is stored: a run that fails before keeps it so.
        let checked = self.checked().get(action).is_some();
        // The tree its Execute started writing beside its input check, once; else one
        // remembered, which a write that ended put before it was forgotten.
        let early = match checked {
            true => None,
            false => self.take_early(action, form).await,
        };
        let known = match (early, checked) {
            (Some((tree, writes)), _) => Some((tree, Some(writes))),
            (None, false) => (self.remembered_tree(action, form, now)).map(|tree| (tree, None)),
            (None, true) => None,
        };
        let started = Instant::now();
        let (dir, not_after, tree, writes) = match known {
            Some((tree, writes)) => {
                let minted = prepare.mint_put_dir(&build, action, now, wall).await;
                self.metrics
                    .step_took(Step::PutDir, form, started.elapsed());
                let minted = minted.map_err(MintError::from)?;
                lasts(minted.not_after, now, wall)?;
                (minted.dir, minted.not_after, tree, writes)
            }
            None => {
                let prepared = (prepare.prepare_put_dir(&build, action, decoded, now, wall)).await;
                self.metrics
                    .step_took(Step::PutDir, form, started.elapsed());
                let prepared = prepared.map_err(MintError::from)?;
                let took = &prepared.took;
                for (step, took) in [
                    (Step::Action, took.action),
                    (Step::Walk, took.walk),
                    (Step::Held, took.held),
                ] {
                    self.metrics.step_took(step, form, took);
                }
                lasts(prepared.not_after, now, wall)?;
                let kept = (prepared.kept, base);
                let (tree, writes) = (self.write_tree(kept, *action, form, now, checked)).await?;
                (prepared.dir, prepared.not_after, tree, Some(writes))
            }
        };
        let live = |held: u64| held >= seconds(now);
        let mut parked = self.parked();
        parked.retain(|_, run| live(run.not_after));
        parked.insert(run, Parked { tree, not_after });
        drop(parked);
        let mut pending = self.pending();
        pending.retain(|_, run| live(run.not_after));
        if let Some(writes) = writes {
            pending.insert(run, Pending { writes, not_after });
        }
        Ok(PackKey::new(dir))
    }

    /// The action tree of `kept`, the closure of `action`, written over the base tree its `base`
    /// holds as `form` says at `now`: its name (its root manifest's digest in hex, or its tree
    /// list's key), as soon as the writer has it, and the task that writes it. The task remembers
    /// the tree for the action once every write of it succeeded, never before. A tree the writer
    /// refuses, or whose lookups fail, has no name: the answer is the writer's.
    async fn write_tree(
        &self,
        (kept, base): (KeptClosure, Arc<OnceLock<BaseTree>>),
        action: kbf_types::Digest,
        form: InputTree,
        now: SystemTime,
        checked: bool,
    ) -> Result<(String, JoinHandle<Result<(), MintError>>), MintError> {
        let started = Instant::now();
        let (writer, trees, checks, metrics) = (
            Arc::clone(&self.writer),
            Arc::clone(&self.trees),
            Arc::clone(&self.checked),
            Arc::clone(&self.metrics),
        );
        let (named, name) = oneshot::channel::<String>();
        let how = self.listing_write(&action, form, checked);
        let writes = tokio::spawn(async move {
            let timed = |timed| metrics.tree_write(form, timed);
            let tree = write_named(&writer, &base, &kept, (form, how), named, timed).await?;
            if checked {
                lock_checked(&checks).remove(&action);
            }
            let expires = now.checked_add(MEMO_TTL).unwrap_or(now);
            lock_trees(&trees).put((action, form), (tree, expires));
            Ok(())
        });
        let Ok(tree) = name.await else {
            // The task ended before it named the tree: its answer is why.
            return Err(match writes.await {
                Ok(Err(why)) => why,
                Ok(Ok(())) | Err(_) => broke(),
            });
        };
        self.metrics.step_took(Step::Tree, form, started.elapsed());
        Ok((tree, writes))
    }
}

/// The actions to check behind `checked`'s lock.
fn lock_checked(
    checked: &Mutex<Bounded<kbf_types::Digest, ()>>,
) -> MutexGuard<'_, Bounded<kbf_types::Digest, ()>> {
    checked.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The trees remembered behind `trees`' lock.
fn lock_trees(trees: &Mutex<Trees>) -> MutexGuard<'_, Trees> {
    trees.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer for a task writing an action tree that ended with no answer of its own.
fn broke() -> MintError {
    MintError::Unavailable("the task writing the action tree ended without an answer".to_owned())
}

/// Writes the action tree of `kept` over the base tree `base` holds as `form` says, `checked`
/// against the store when a job of the action did not start for an object the store lost (and
/// a tree list with its sidecar republished, as `how` says), and sends its name (its root
/// manifest's digest in hex, or its tree list's key) to `named` as soon as the writer has it,
/// before any write. The stages of the tree's writes are told to `timed` (as manifests: its
/// blobs, manifests and root; as a tree list: its blobs, the list and its sidecar), with each
/// write of the manifests, the root or the list and how many manifests it wrote
/// ([`WriteTimed`]). Returns the name once every write succeeded.
async fn write_named(
    writer: &TreeWriter,
    base: &OnceLock<BaseTree>,
    kept: &KeptClosure,
    (form, how): (InputTree, ListingWrite),
    named: oneshot::Sender<String>,
    timed: impl Fn(WriteTimed) + Send + Sync,
) -> Result<String, MintError> {
    // The mint checked the base before it collected the closure, and a base once set stays.
    let Some(base) = base.get() else {
        return Err(broke());
    };
    let tree = match form {
        InputTree::Manifests => {
            let of_tree = move |tree: &ActionTree| {
                let _ = named.send(tree.digest().to_string());
            };
            let tree = match how.checked {
                true => writer.write_checked_named(kept, base, of_tree, timed).await,
                false => writer.write_named(kept, base, of_tree, timed).await,
            };
            tree.map(|tree| tree.digest().to_string())
        }
        InputTree::Provider => {
            let of_list = move |listing: &Listing| {
                let _ = named.send(listing.key().to_owned());
            };
            let listing = (writer.write_listing_with(kept, base, how, of_list, timed)).await;
            listing.map(|listing| listing.key().to_owned())
        }
    };
    tree.map_err(|no| {
        let why = format!("no action tree: {no}");
        match no {
            NoTree::Lost { blobs } => MintError::Missing(blobs),
            _ if no.why() == "store" => MintError::Unavailable(why),
            _ => MintError::Refused(why),
        }
    })
}

fn reason(why: kbf_front::RejectReason) -> RejectReason {
    use kbf_front::RejectReason as Front;
    match why {
        Front::Missing => RejectReason::Missing,
        Front::WrongKey => RejectReason::WrongKey,
        Front::TooLarge => RejectReason::TooLarge,
        Front::Malformed => RejectReason::Malformed,
        Front::HashMismatch => RejectReason::HashMismatch,
        Front::BadManifest => RejectReason::BadManifest,
        Front::Incomplete => RejectReason::Incomplete,
        Front::Expired => RejectReason::Expired,
        Front::Claimed => RejectReason::Claimed,
    }
}

#[cfg(test)]
#[path = "front_tests.rs"]
mod tests;

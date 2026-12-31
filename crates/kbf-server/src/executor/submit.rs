//! What a run becomes: the job id that makes its submit idempotent, and the job.
//!
//! A run is one job ([`job_id`]): its id is the run's operation and attempt, with the hash of
//! the frontends' name before it, so a submit sent again with the job its run kept, after its
//! answer was lost, names the job already made, and the service answers from it; and a frontend
//! that takes up an unfinished operation from the state store computes the same id. Two labels
//! name the frontends and the process; a third, `size-class`, names the action's class
//! ([`crate::executor::size_class`]), its target, what runs, its output path's first directory
//! under the target and whether it is a test, and a fourth,
//! `size-fallback`, the class of its kind (what runs), whose history sizes the job while its
//! own class has too few runs; a whole-host job, which books a whole host and so is never
//! sized, has neither, and an action with no program has no kind. The job's `history_key` is
//! the key the job service keeps its usage history under: the client's `<target_id>
//! <action_mnemonic>` when it sent both, else the action's paths' `<target> <action kind> <output
//! path>` as they are, less a Rust unit's cargo unit hash, so each action of a target has a
//! history of its own ([`SizeClass::history_key`]); empty for an action with none and for a
//! whole-host job.
//!
//! A Linux run commits into a put directory (`--task-out-root`, [`Config::task_out`]) and is a
//! job ([`put_dir_spec`]): no image, its root the action tree as its one layer (tierstore's
//! mount provider naming its tree list, [`provider_layer`], the default; or with
//! `--executor-input-tree manifests` the host directory of its manifests; an action a host
//! refused the tree list of as not mountable is taken to the host directory,
//! [`Ingest::input_tree`]), the task tool of the base tree as its program, the put directory mounted read-write at `/out`, no network, no files and no secret.
//! It names no CPU, memory or disk, so the job service books it what the history of its size
//! class says, or, for an action whose platform asks for a whole machine
//! (`kbf-lease=whole_machine`), it needs the whole host and nothing beside it ([`Booking`]); it
//! is of a Linux host in a container, of the configured architecture or, for an action that
//! names arm64 on an executor that serves it, of arm64 ([`crate::executor::arch`]), for the run's
//! time limit and the run margin. The time limit is the action's timeout, or for an action that names none
//! a multiple of its class's slowest successful run or, with no such run yet, the longest run
//! ([`crate::executor::time_limit`]); every job, Linux and Mac, carries it in its
//! `kbf-time-limit` label. An action whose platform names an architecture (`ISA`, `Arch`) the
//! executor does not serve is refused as the caller's, no capable worker, before its put
//! directory is minted ([`crate::executor::arch`]), Linux and Mac alike. A whole-host run cannot
//! be a put-directory job: the job service gives a whole-host job no layer and no mount, so it is refused as the caller's. An
//! executor given no roots refuses every run as the caller's, naming `--task-out-root`. An action
//! whose platform asks for the FUSE device (`fuse-device=true`) is a job whose constraints also
//! ask for it (`fuse_device`); a Mac or VM action that asks for it is refused as the caller's
//! before its put directory is minted ([`crate::executor::fuse`]).
//!
//! An action whose platform books a VM (`kbf-lease=vm`, [`kbf_front::VmLease`]) is a
//! put-directory job with `runtime` vm and its guest image as `vm.image`, and the CPUs and
//! memory its `kbf-book-cpus` and `kbf-book-mem-gib` name as its needs: the VM is booked in
//! full, so the job has no size class and no history key, as a whole-host job has none. Its tree
//! and put directory are mounts, as a Mac job's are, not a layer: no layer and no image, the tree
//! (always its tree list) read-only and the put directory read-write under `/work`, the tree's
//! task tool as its program, and the task's `pack` as its one output (`vm.outputs`), which the
//! job service copies back into the put directory before it answers the job's end
//! ([`crate::executor::vm_job`]). Its constraints, network, wall limit and retry policy are a
//! container job's. A Mac action cannot book a VM: it is refused as the caller's. The job service
//! places a VM job with mounts only on a host that reports `vm-mounts`.
//!
//! An action whose platform asks for a Mac is a Mac job ([`crate::executor::mac`]): the
//! release's `kbf-task` bundle, the tree (always its tree list, from tierstore's mount provider)
//! and the put target mounted under `/work`, no layer, of any Mac (`os=macos`, `arch=arm64`, no
//! `exec`), with no CPU or memory and the class's labels; the job writes its pack in its own
//! folder and the Mac's agent commits it under the minted key. It is refused as the caller's on
//! an executor with no Macs, when it asks for a newer macOS than they run, and as for Linux for
//! a whole machine or with no roots.
//!
//! Every job, Linux and Mac, asks the job service for one attempt ([`ONE_ATTEMPT`]): the service
//! starts no further attempt of it after a lost host or a start failure, so the only reruns of
//! such an ending are kbf's own, each a new job under the next attempt's id with a new put
//! directory (`RESUBMITS` in `crate::executor::outcome`). A job service that requeues a job
//! with no policy under the same id would otherwise run it again into the put directory it
//! already wrote, up to its own bound for each of kbf's reruns. Neither the placements the
//! service makes again within the one attempt (a host's refusal such as no-capacity or
//! host-held) nor the memory endings it runs again whatever the policy says are changed by it.
//!
//! A [`JobSpec`] is sent and kept, and never logged.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use js_proto::v1::{Constraints, JobSpec, Needs, NetworkLevel, RetryPolicy, Runtime, VmSpec};
use kbf_front::{ActionLabel, DecodedAction, VmLease};
use kbf_proto::reapi::Digest;
use ring::digest::{SHA256, digest};
use tokio::time::Instant;

use crate::executor::arch;
use crate::executor::config::{Config, InputTree};
use crate::executor::fuse;
use crate::executor::mac::{MacJob, MacOptions, System, check_version, mac_argv, mac_spec};
use crate::executor::metrics::Metrics;
use crate::executor::out::{PutDirRoots, TASK_IN_TREE, provider_layer};
use crate::executor::outcome::Settled;
use crate::executor::size_class::{SIZE_CLASS_LABEL, SIZE_FALLBACK_LABEL, SizeClass};
use crate::executor::task::{PackKey, RunId, build_id, put_dir_argv};
use crate::executor::time_limit::{History, TIME_LIMIT_LABEL, TimeLimit, class_key, os_of};
use crate::executor::traits::{InputsError, MintError};
use crate::executor::vm_job::{vm_command, vm_mounts, vm_outputs};
use crate::executor::{Ingest, Inputs};

/// The label every job of this executor carries, valued with the frontends' name.
pub(crate) const FRONTEND_LABEL: &str = "kbf-frontend";

/// The label every job carries beside the frontends': valued with the id of the process that
/// submitted it.
pub(super) const INSTANCE_LABEL: &str = "kbf-instance";

/// The retry policy of every job kbf submits: one attempt, the first, and no backoff, which a
/// job that is never retried has no use for.
pub(super) const ONE_ATTEMPT: RetryPolicy = RetryPolicy {
    max_attempts: 1,
    initial_backoff_seconds: None,
    max_backoff_seconds: None,
};

/// The id of the job of `run`:
/// `k<the first 8 hex digits of the sha256 of the frontend id>-<operation>-<attempt>`.
///
/// It is at most 41 bytes (`k`, 8 digits, two dashes and two decimal numbers of at most 20 and
/// 10 digits) of letters, digits and dashes, which the service takes. The frontend id is
/// hashed, not written, so an id of any length fits and two farms' ids do not meet. Equal
/// inputs give equal ids: that is what makes a submit sent again name the job already made, and
/// lets a frontend that takes up the operation read the job back. It has three parts where the
/// ids of earlier releases had four, so it never names one of their jobs.
#[must_use]
pub fn job_id(frontend: &str, run: RunId) -> String {
    let hash = digest(&SHA256, frontend.as_bytes());
    let prefix = hash
        .as_ref()
        .iter()
        .take(4)
        .fold(0_u32, |acc, byte| (acc << 8) | u32::from(*byte));
    format!("k{prefix:08x}-{}", build_id(run))
}

/// A job ready to submit.
pub(super) struct Prepared {
    pub(super) spec: JobSpec,
    pub(super) key: PackKey,
    /// The run's time limit ([`TimeLimit`]): the deadline a refused start is placed again
    /// within ([`super::refused`]).
    pub(super) timeout: Duration,
    /// The form the job's action tree was written in: what the steps after the preparation are
    /// labelled with ([`crate::executor::steps`]).
    pub(super) form: InputTree,
}

impl From<InputsError> for Settled {
    fn from(error: InputsError) -> Self {
        match error {
            InputsError::Invalid(why) => Self::Invalid(why),
            InputsError::Unavailable(why) => Self::Infra(why),
        }
    }
}

/// `image` as the job service takes it, if it is pinned by digest: a name, then `@sha256:`
/// and 64 lower-case hex digits, as the service checks it. The `docker://` scheme the platform
/// property carries is dropped.
pub(super) fn pinned(image: &str) -> Result<String, Settled> {
    let image = image.strip_prefix("docker://").unwrap_or(image);
    let lower_hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let pinned = image
        .rsplit_once("@sha256:")
        .is_some_and(|(name, d)| !name.is_empty() && d.len() == 64 && d.bytes().all(lower_hex));
    match pinned {
        true => Ok(image.to_owned()),
        false => Err(Settled::Invalid(format!(
            "the action's image {image:?} is not pinned by an @sha256 digest"
        ))),
    }
}

fn require(ok: bool, why: impl FnOnce() -> String) -> Result<(), Settled> {
    match ok {
        true => Ok(()),
        false => Err(Settled::Invalid(why())),
    }
}

/// Whole seconds of `wall`, rounded up: a job is never given less than it asks for.
pub(super) fn wall_seconds(wall: Duration) -> u64 {
    wall.as_secs() + u64::from(wall.subsec_nanos() > 0)
}

/// What a run asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Booking {
    /// A share of a host, which the job service sizes from the job's class.
    Share,
    /// The whole host, with no other job beside it (`kbf-lease=whole_machine`).
    WholeHost,
}

impl Booking {
    /// What an action asks for: the whole host when its platform says `whole_machine`.
    pub(super) const fn of(whole_machine: bool) -> Self {
        match whole_machine {
            true => Self::WholeHost,
            false => Self::Share,
        }
    }

    /// What a job needs. A share names no CPU, no memory and no disk: the job service books
    /// the CPU and the memory from the history of the job's size class (its label), and the
    /// pool books no disk, so the job is placed on any host whatever disk it reports and writes
    /// to its host's scratch with no quota. The whole host is asked for alone: the job service
    /// takes a whole-host job only with no other need, and the host's cores and memory are all
    /// the job's.
    fn needs(self) -> Needs {
        Needs {
            whole_host: self == Self::WholeHost,
            ..Needs::default()
        }
    }

    /// The class to label the job with: `class` for a share, none for the whole host, which
    /// is never sized and whose runs would teach the class a whole host's use.
    fn class(self, class: &SizeClass) -> Option<&SizeClass> {
        (self != Self::WholeHost).then_some(class)
    }
}

/// What preparing a run reads.
pub(super) struct Preparer<'a> {
    pub(super) cfg: &'a Config,
    pub(super) inputs: &'a Arc<dyn Inputs>,
    pub(super) ingest: &'a Arc<dyn Ingest>,
    /// Where the steps of the preparation are timed.
    pub(super) metrics: &'a Metrics,
    /// The slowest successful run of each class, which the time limit of an action that names
    /// no timeout comes from.
    pub(super) history: &'a History,
}

/// The job of `run`, which runs `action` with `booking`, with its put directory: `action`'s
/// facts and closure from `decoded`, the Action and Command its Execute decoded, when there are
/// any, else from the CAS, and its history key from what the client `sent` or else the facts.
pub(super) async fn prepare(
    ctx: &Preparer<'_>,
    run: RunId,
    (action, decoded, sent): (&Digest, Option<&DecodedAction>, &ActionLabel),
    booking: Booking,
) -> Result<Prepared, Settled> {
    let started = Instant::now();
    let facts = ctx.inputs.action(action, decoded).await;
    ctx.metrics.facts_took(started.elapsed());
    let facts = facts?;
    let class = &facts.size_class;
    // Only a job labelled with its class teaches the class: not a whole-host or VM job.
    let taught = (facts.vm.is_none() && booking.class(class).is_some())
        .then(|| class_key(os_of(&facts.system), class.as_str()));
    let slowest = taught.and_then(|key| ctx.history.slowest(&key));
    let limit = TimeLimit::of(facts.timeout, slowest, ctx.cfg);
    let timeout = limit.limit;
    require(timeout <= ctx.cfg.max_run, || {
        format!("the action's timeout {timeout:?} is over the executor's limit")
    })?;
    pinned(&facts.image)?;
    let host_arch = arch::check(facts.arch, &facts.system, ctx.cfg).map_err(Settled::Invalid)?;
    fuse::check(facts.fuse_device, &facts.system, facts.vm.is_some()).map_err(Settled::Invalid)?;
    let wall = ctx.cfg.wall(timeout);
    if let System::Macos {
        os_version,
        options,
    } = facts.system
    {
        require(facts.vm.is_none(), || {
            "a kbf-lease=vm action runs in a Linux VM of the job service: it cannot ask for a Mac"
                .to_owned()
        })?;
        let times = (limit, wall);
        let action = (action, decoded);
        let asked = (os_version, options);
        return prepare_mac(ctx, run, action, booking, times, asked, (class, sent)).await;
    }
    let Some(roots) = &ctx.cfg.task_out else {
        return Err(no_roots("a Linux action"));
    };
    require(booking != Booking::WholeHost, || {
        "a whole_machine action cannot commit into a put directory: the job service gives a \
         whole-host job no mount"
            .to_owned()
    })?;
    // Asked once: the frontend's miss path may have taken the action to manifests, and the mint
    // and the layer must agree on the form. A VM's tree is a mount of its tree list, always.
    let form = match facts.vm {
        Some(_) => InputTree::Provider,
        None => ctx.ingest.input_tree(action, ctx.cfg.input_tree),
    };
    let key = minted(ctx, run, (action, decoded), wall, form).await?;
    let tree = ctx.inputs.tree(run).await?;
    let job = PutDirJob {
        roots,
        dir: &key,
        tree: &tree,
        form,
        vm: facts.vm.as_ref(),
        fuse_device: facts.fuse_device,
        arch: host_arch,
    };
    let spec = put_dir_spec(
        ctx,
        &job,
        run,
        action,
        (limit, wall),
        (booking, class, sent),
    );
    Ok(Prepared {
        spec,
        key,
        timeout,
        form,
    })
}

/// The refusal of a run of `what` when the executor was given no roots for the put directories.
fn no_roots(what: &str) -> Settled {
    Settled::Invalid(format!(
        "{what} commits into a put directory: give --task-out-root"
    ))
}

/// The Mac job of `run`, which runs `action` with `booking` for `times` (the time limit and the
/// wall limit) on a Mac of at least `os_version` when it names one, with the native `options` it
/// asked for, labelled with `class`: refused as the caller's when this executor has no Macs, when
/// the action asks for a newer macOS than they run, when it asks for a whole machine, or when the
/// executor has no roots for its put directory. Nothing else of the action's platform (an
/// `xcode`, say) is read or sent.
async fn prepare_mac(
    ctx: &Preparer<'_>,
    run: RunId,
    (action, decoded): (&Digest, Option<&DecodedAction>),
    booking: Booking,
    (limit, wall): (TimeLimit, Duration),
    (os_version, options): (Option<u32>, MacOptions),
    (class, sent): (&SizeClass, &ActionLabel),
) -> Result<Prepared, Settled> {
    let Some(pool) = &ctx.cfg.mac else {
        return Err(Settled::Invalid(
            "the action asks for a Mac, and this executor has none (--executor-mac-task-bundle)"
                .to_owned(),
        ));
    };
    check_version(os_version, pool).map_err(Settled::Invalid)?;
    if booking == Booking::WholeHost {
        return Err(Settled::Invalid(
            "a whole_machine action cannot run on a Mac of the job service: it commits into a \
             put directory, and a whole-host job has no mount"
                .to_owned(),
        ));
    }
    let Some(linux) = &ctx.cfg.task_out else {
        return Err(no_roots("a Mac action"));
    };
    // A Mac has no host directory of manifests: its tree is always its tree list, which
    // tierstore's provider answers with the tree on its NFS loopback mount.
    let key = minted(ctx, run, (action, decoded), wall, InputTree::Provider).await?;
    let tree = ctx.inputs.tree(run).await?;
    let spec = mac_spec(MacJob {
        job_id: job_id(&ctx.cfg.frontend, run),
        pool,
        roots: pool.roots(linux),
        dir: key.as_str(),
        tree: &tree,
        args: mac_argv(action, run, limit.limit),
        needs: booking.needs(),
        wall_seconds: wall_seconds(wall),
        labels: labels(ctx, Some(class), limit),
        history_key: class.history_key(sent).unwrap_or_default(),
        options,
    });
    Ok(Prepared {
        spec,
        key,
        timeout: limit.limit,
        form: InputTree::Provider,
    })
}

/// The put directory of `run`, from the frontend's ingest, its input tree written as `tree` says.
async fn minted(
    ctx: &Preparer<'_>,
    run: RunId,
    (action, decoded): (&Digest, Option<&DecodedAction>),
    wall: Duration,
    tree: InputTree,
) -> Result<PackKey, Settled> {
    let minted = ctx.ingest.mint(run, action, wall, tree, decoded).await;
    minted.map_err(not_minted)
}

/// What a run whose put directory or action tree could not be had settles as: a mint's
/// failure, or the failure of the tree's writes after the mint named it
/// ([`Ingest::stored`](crate::executor::Ingest::stored)).
pub(super) fn not_minted(error: MintError) -> Settled {
    match error {
        MintError::Refused(why) => Settled::Invalid(format!("no put directory: {why}")),
        MintError::Unavailable(why) => Settled::Infra(format!("no put directory: {why}")),
        MintError::Missing(digests) => Settled::Missing(digests),
    }
}

/// The labels of a job: the frontends' name, this process's id and the run's time `limit`, and
/// its size class and the class of its kind if it has them.
fn labels(
    ctx: &Preparer<'_>,
    class: Option<&SizeClass>,
    limit: TimeLimit,
) -> BTreeMap<String, String> {
    let kind = class.and_then(SizeClass::kind);
    let class = class.map(|class| (SIZE_CLASS_LABEL, class.as_str()));
    let limit = limit.label();
    [
        (FRONTEND_LABEL, ctx.cfg.frontend.as_str()),
        (INSTANCE_LABEL, ctx.cfg.instance.as_str()),
        (TIME_LIMIT_LABEL, limit.as_str()),
    ]
    .into_iter()
    .chain(class)
    .chain(kind.map(|kind| (SIZE_FALLBACK_LABEL, kind)))
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

/// The history key of a job of `class` that its client `sent` ([`SizeClass::history_key`]);
/// empty, which names none, for a job with no class: a whole-host job is never sized.
fn history_key(class: Option<&SizeClass>, sent: &ActionLabel) -> String {
    class
        .and_then(|class| class.history_key(sent))
        .unwrap_or_default()
}

/// Where a put-directory job reads and writes: the roots, the run's put directory
/// (`cas/b/<run>/<nonce>`) and its action tree (the digest in hex, or with
/// [`InputTree::Provider`] the key of its tree list).
struct PutDirJob<'a> {
    roots: &'a PutDirRoots,
    dir: &'a PackKey,
    tree: &'a str,
    /// The form `tree` was written in, which the layer names it by.
    form: InputTree,
    /// The VM the action books, or `None` for a job of the host's own runtime.
    vm: Option<&'a VmLease>,
    /// Whether the job asks for the FUSE device ([`crate::executor::fuse`]).
    fuse_device: bool,
    /// The architecture the job asks its host for ([`arch::check`]).
    arch: &'a str,
}

/// What a put-directory job needs, the class it is labelled with, and what it runs in: with a VM,
/// the VM's CPUs and memory, no class, and `runtime` vm with its guest image and its pack as its
/// output; else `booking`'s needs and class and the host's own runtime, named by no field, as
/// before VMs.
fn runs_in<'c>(
    vm: Option<&VmLease>,
    booking: Booking,
    class: &'c SizeClass,
) -> (Needs, Option<&'c SizeClass>, Runtime, Option<VmSpec>) {
    let Some(vm) = vm else {
        return (
            booking.needs(),
            booking.class(class),
            Runtime::Unspecified,
            None,
        );
    };
    let needs = Needs {
        cpu_millis: vm.cpu_millis(),
        memory_bytes: vm.memory_bytes(),
        ..Needs::default()
    };
    let spec = VmSpec {
        image: vm.image.to_string(),
        outputs: vm_outputs(),
    };
    (needs, None, Runtime::Vm, Some(spec))
}

/// The job of `run` of `job`, with its booking and size class: the tree is the root, the tool of
/// the base tree runs, the directory is at `/out`, and nothing else is given; or, for a VM, the
/// tree and the directory are mounted under `/work`, and the tool of the tree runs
/// ([`crate::executor::vm_job`]).
fn put_dir_spec(
    ctx: &Preparer<'_>,
    job: &PutDirJob<'_>,
    run: RunId,
    action: &Digest,
    (limit, wall): (TimeLimit, Duration),
    (booking, class, sent): (Booking, &SizeClass, &ActionLabel),
) -> JobSpec {
    let (needs, class, runtime, vm) = runs_in(job.vm, booking, class);
    let (command, args, layers, mounts) = match job.vm {
        None => (
            TASK_IN_TREE.to_owned(),
            put_dir_argv(action, run, limit.limit),
            vec![match job.form {
                InputTree::Manifests => job.roots.layer(job.tree),
                InputTree::Provider => provider_layer(job.tree),
            }],
            vec![job.roots.mount(job.dir.as_str())],
        ),
        // No layer: the guest image is the root, and the tree a mount.
        Some(_) => (
            vm_command(),
            mac_argv(action, run, limit.limit),
            Vec::new(),
            vm_mounts(job.roots, job.dir.as_str(), job.tree),
        ),
    };
    JobSpec {
        job_id: job_id(&ctx.cfg.frontend, run),
        // No image: the action tree is the whole root, the base tree in it; or the guest image is.
        image: String::new(),
        command,
        args,
        env: BTreeMap::new(),
        needs: Some(needs),
        constraints: Some(Constraints {
            fuse_device: job.fuse_device,
            arch: job.arch.to_owned(),
            ..ctx.cfg.constraints()
        }),
        wall_limit_seconds: Some(wall_seconds(wall)),
        // The inputs are the tree and the outputs the mount: the job reaches nothing.
        network: NetworkLevel::None.into(),
        ports: Vec::new(),
        host_ports: Vec::new(),
        // The native options are a Mac job's only.
        native: None,
        layers,
        mounts,
        files: Vec::new(),
        priority: 0,
        labels: labels(ctx, class, limit),
        history_key: history_key(class, sent),
        retry: Some(ONE_ATTEMPT),
        callback: None,
        runtime: runtime.into(),
        vm,
    }
}

#[cfg(test)]
#[path = "submit_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "submit_put_dir_tests.rs"]
mod put_dir_tests;

#[cfg(test)]
#[path = "submit_mac_tests.rs"]
mod mac_tests;

#[cfg(test)]
#[path = "submit_vm_tests.rs"]
mod vm_tests;

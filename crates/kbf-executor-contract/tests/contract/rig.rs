//! The rig: the real executor, a stand-in job service on loopback, and the farm's hosts as the
//! test moves them.
//!
//! The executor is built as the frontend builds it (`Executor::new`, the default config but the
//! frontend's name and its put-directory root) and driven only through `kbf_front::Dispatch`:
//! an Execute is a [`Dispatch::submit`], a client waits on its ticket's stage, and a client
//! whose stream is cut drops its ticket. The job service is `kbf_job_client::fake`, the
//! service's gRPC API and rules on a loopback port; what the executor reads of an action and of
//! a job's pack is faked as the rest of the frontend would answer it.
//!
//! Time is tokio's paused clock, moved one poll at a time by [`Rig::poll`], with the job
//! service's clock moved with it. No assertion reads a clock: a test checks what the stand-in
//! and the tickets show after each poll.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use js_proto::v1::{ExecMode, Job, JobState, Shape};
use kbf_front::{
    Arrival, DecodedAction, Described, Dispatch as _, Finished, PresubmitSplit, Recorder, Stage,
    Submission, Ticket,
};
use kbf_job_client::fake::{FakeJobServer, Machine};
use kbf_proto::reapi::{ActionResult, Digest};
use kbf_server::executor::{
    ActionFacts, Config, Deps, Executor, Ingest, Ingested, InputTree, Inputs, InputsError, Metrics,
    MintError, PackKey, PutDirRoots, RunId, SizeClass, System, UntrustedLimits, build_id,
};
use kbf_types::{ActionKey, DigestFunction};
use tokio::sync::watch;

/// The frontend the executor submits as.
pub const FRONTEND: &str = "front-1";

/// The image every action runs in, pinned by digest as the job service requires.
const IMAGE: &str = "docker://registry.test/app@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The action tree every run is told to read its root from: 64 hex digits.
const TREE: &str = "efefefefefefefefefefefefefefefefefefefefefefefefefefefefefefefef";

/// Each action's timeout: 3000 s, the executor's least time limit from history
/// (`--executor-default-timeout-secs`), so no operation here meets its deadline. The faults the tests make last minutes; what they
/// hold is that the faults spend no attempt, and a deadline reached is a different ending.
pub const TIMEOUT: Duration = Duration::from_secs(3000);

/// How many polls the rig waits for something the executor does promptly once nothing stops
/// it: twice the longest wait the executor makes between two placements of a job refused for
/// capacity (30 s, with up to half of it again as jitter) at the default poll.
pub const PROMPTLY: u32 = 360;

/// The digest of the action of `tag`: hash `[tag; 32]`, size `tag`.
pub fn digest_of(tag: u8) -> kbf_types::Digest {
    kbf_types::Digest::new(DigestFunction::Sha256, [tag; 32], u64::from(tag))
}

/// The size class of every action here, a build of `root//pkg:t`.
fn class() -> SizeClass {
    let out = "buck-out/v2/art/root/7a3c1e9f0b2d4c68/pkg/__t__/o".to_owned();
    SizeClass::of_action(&kbf_server::action_usage::Shape::of(
        &["cc".to_owned()],
        &[out],
    ))
}

/// What the executor reads of an action: the image, the timeout and a Linux system.
struct FakeInputs;

#[tonic::async_trait]
impl Inputs for FakeInputs {
    async fn action(
        &self,
        _action: &Digest,
        _decoded: Option<&DecodedAction>,
    ) -> Result<ActionFacts, InputsError> {
        Ok(ActionFacts {
            image: IMAGE.to_owned(),
            timeout: Some(TIMEOUT),
            system: System::Linux,
            arch: None,
            vm: None,
            fuse_device: false,
            size_class: class(),
        })
    }

    async fn tree(&self, _run: RunId) -> Result<String, InputsError> {
        Ok(TREE.to_owned())
    }
}

/// The frontend's read of a task's pack: every pack holds a result of exit code 0.
#[derive(Default)]
struct FakeIngest {
    minted: AtomicU64,
}

#[tonic::async_trait]
impl Ingest for FakeIngest {
    async fn mint(
        &self,
        run: RunId,
        _action: &Digest,
        _wall: Duration,
        _tree: InputTree,
        _decoded: Option<&DecodedAction>,
    ) -> Result<PackKey, MintError> {
        let n = self.minted.fetch_add(1, Ordering::SeqCst);
        Ok(PackKey::new(format!("cas/b/{}/{n:032x}-0", build_id(run))))
    }

    async fn ingest(
        &self,
        _run: RunId,
        _key: &PackKey,
        _action: &Digest,
        _limits: &UntrustedLimits,
    ) -> Ingested {
        Ingested::Ran {
            result: Box::new(ActionResult::default()),
            cached: true,
        }
    }
}

/// A Linux host of 16 cores, 64 GiB of memory and 1 TiB of disk that runs containers.
fn machine() -> Machine {
    Machine {
        shape: Shape {
            cpu_millis: 16_000,
            memory_bytes: 64 << 30,
            gpus: 0,
            gpu_class: String::new(),
            disk_bytes: Some(1 << 40),
        },
        os: "linux".to_owned(),
        arch: "x86_64".to_owned(),
        exec: ExecMode::Container,
        xcodes: Vec::new(),
    }
}

/// An Execute's ticket: the operation's name and the stage its client waits on. Dropping it is
/// the client's stream ending.
pub struct Caller {
    pub name: String,
    pub stage: watch::Receiver<Stage>,
}

impl Caller {
    fn of(ticket: Ticket) -> Self {
        Self {
            name: ticket.name,
            stage: ticket.stage,
        }
    }

    /// How the operation ended, once it has.
    pub fn finished(&self) -> Option<Finished> {
        match &*self.stage.borrow() {
            Stage::Done(finished) => Some(finished.clone()),
            _ => None,
        }
    }
}

/// Whether a job in `state` holds a slot of its host: placed on it, starting or running.
pub fn holds_a_slot(state: JobState) -> bool {
    matches!(
        state,
        JobState::Placed | JobState::Starting | JobState::Running
    )
}

/// The stand-in job service, its hosts, and the executor that submits to it.
pub struct Rig {
    pub fake: Arc<FakeJobServer>,
    pub exec: Executor,
    pub cfg: Config,
    metrics: Arc<Metrics>,
}

impl Rig {
    /// A job service with the hosts `hosts`, and an executor of the default config.
    pub async fn start(hosts: &[&str]) -> Self {
        let fake = FakeJobServer::start().await.expect("a loopback port");
        for host in hosts {
            fake.add_host(host, machine());
        }
        let mut cfg = Config::new(FRONTEND);
        cfg.task_out = Some(PutDirRoots::new("/mnt/ts/put").expect("roots"));
        let (recorder, recording) = Recorder::new(1 << 20, 256);
        tokio::spawn(recording.run());
        let metrics = Arc::new(Metrics::default());
        let deps = Deps {
            clients: fake.client().expect("a client").into(),
            ingest: Arc::new(FakeIngest::default()),
            inputs: Arc::new(FakeInputs),
            metrics: Arc::clone(&metrics),
            store: None,
            recorder,
        };
        let exec = Executor::new(cfg.clone(), deps).expect("a valid config");
        Self {
            fake: Arc::new(fake),
            exec,
            cfg,
            metrics,
        }
    }

    /// An Execute of the action of `tag`, as Buck2 sends one: no target, no action kind.
    pub fn execute(&self, tag: u8) -> Caller {
        let submission = Submission {
            key: ActionKey {
                instance: "main".to_owned(),
                action: digest_of(tag),
            },
            whole_machine: false,
            call: None,
            described: Described {
                arguments: vec!["/bin/run".to_owned()],
                outputs: Vec::new(),
                label: kbf_front::ActionLabel::default(),
            },
            evidence: Default::default(),
            decoded: None,
            arrival: Arrival::now(),
            presubmit: PresubmitSplit::default(),
            run_token: None,
        };
        Caller::of(self.exec.submit(submission).expect("the executor takes it"))
    }

    /// A WaitExecution of the operation `name`, as a client that comes back for its answer.
    pub fn wait(&self, name: &str) -> Option<Caller> {
        self.exec.wait(name).map(Caller::of)
    }

    /// Every job the stand-in holds.
    pub fn jobs(&self) -> Vec<Job> {
        self.fake.jobs()
    }

    /// The jobs of the action of `tag`, as the task's `--action` argument names it.
    pub fn jobs_of(&self, tag: u8) -> Vec<Job> {
        let hash = format!("{tag:02x}").repeat(32);
        let want = format!("{hash}/{tag}");
        self.jobs()
            .into_iter()
            .filter(|job| {
                let spec = self.fake.submitted(&job.id).unwrap_or_default();
                let args = spec.args;
                let at = args.iter().position(|a| a == "--action");
                at.and_then(|i| args.get(i + 1)).map(String::as_str) == Some(want.as_str())
            })
            .collect()
    }

    /// How many `SubmitJob` calls the stand-in has handled.
    pub fn submits(&self) -> usize {
        let calls = self.fake.calls();
        let submits = calls
            .iter()
            .filter(|call| matches!(call, kbf_job_client::fake::Call::SubmitJob(_)));
        submits.count()
    }

    /// The executor's metrics page, as `GET /metrics` shows it.
    pub fn page(&self) -> String {
        let mut page = String::new();
        self.metrics.render(&mut page);
        page
    }

    /// One poll of the executor passes: the clocks move by the poll, and the executor's tasks
    /// and their calls to the stand-in run to rest.
    pub async fn poll(&self) {
        self.step(self.cfg.poll).await;
    }

    /// The clocks move by `by` at once, and the executor's tasks and their calls to the stand-in
    /// run to rest: each timer due within `by` fires once, as a poll that comes late.
    pub async fn step(&self, by: Duration) {
        tokio::time::advance(by).await;
        self.fake.advance(by);
        settle().await;
    }

    /// Polls pass, `farm` moving the stand-in's jobs after each, until `ready`.
    ///
    /// # Panics
    /// Not within [`PROMPTLY`] polls.
    pub async fn until(
        &self,
        what: &str,
        mut farm: impl FnMut(&Self),
        mut ready: impl FnMut(&Self) -> bool,
    ) {
        for _ in 0..PROMPTLY {
            if ready(self) {
                return;
            }
            self.poll().await;
            farm(self);
        }
        panic!("never, within {PROMPTLY} polls: {what}");
    }
}

/// Lets the tasks the executor spawned run to rest, and their calls in flight to the stand-in
/// on loopback be answered. Each round waits on a blocking task that does nothing, which lets
/// the runtime park on its I/O driver as one with nothing to run does; no time passes, real or
/// virtual. The rounds are those of the executor's own tests (`kbf-server`'s
/// `executor::tests::settle`), whose rig is the same stand-in on the same paused clock.
pub async fn settle() {
    for _ in 0..48 {
        let _ = tokio::task::spawn_blocking(|| ()).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }
}

// ---- what the farm's hosts do

/// No host has room: every job the stand-in holds queued fails to start for want of capacity,
/// as the job service answers one no host could take within its queue wait.
pub fn no_capacity(rig: &Rig) {
    for job in rig.jobs() {
        if job.state() == JobState::Queued {
            let refused = rig
                .fake
                .fail_to_start(&job.id, js_proto::v1::StartFailureCode::NoCapacity);
            assert!(refused, "{} failed to start", job.id);
        }
    }
}

/// The hosts have room: each queued job is placed on `host`, starts, runs and exits 0.
pub fn runs_to_the_end(host: &'static str) -> impl FnMut(&Rig) {
    move |rig: &Rig| {
        for job in rig.jobs() {
            if job.state() == JobState::Queued {
                assert!(rig.fake.place(&job.id, host), "{} is placed", job.id);
                assert!(rig.fake.starting(&job.id), "{} is starting", job.id);
                assert!(rig.fake.run(&job.id), "{} is running", job.id);
            }
            if job.state() == JobState::Running && !job.cancel_requested {
                assert!(rig.fake.finish(&job.id, 0), "{} finishes", job.id);
            }
        }
    }
}

/// The hosts take every queued job and keep it running; a host asked to stop a job stops it.
pub fn runs_until_stopped(host: &'static str) -> impl FnMut(&Rig) {
    move |rig: &Rig| {
        for job in rig.jobs() {
            if job.state() == JobState::Queued {
                assert!(rig.fake.place(&job.id, host), "{} is placed", job.id);
                assert!(rig.fake.starting(&job.id), "{} is starting", job.id);
                assert!(rig.fake.run(&job.id), "{} is running", job.id);
            } else if holds_a_slot(job.state()) && job.cancel_requested {
                assert!(rig.fake.host_stopped(&job.id), "{} is stopped", job.id);
            }
        }
    }
}

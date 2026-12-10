//! A job service in the process, for tests of the code above [`Client`](crate::Client).
//!
//! [`FakeJobServer`] listens on a loopback port and serves the generated `JobService` of
//! `js-proto` with the service's rules (design sections 3.2 and 5.3):
//!
//! - **Submit is idempotent on the job id.** The same id with the same job (every field but
//!   the priority) is answered from the job it made, in whatever state it is now; the same id
//!   with a different job is `ALREADY_EXISTS` with the `job-id-conflict` refusal. An id is
//!   free again once the retention window of the job that held it has passed. A job with no
//!   id gets one (`j-<counter>`).
//! - **Admission.** A job that no host ([`add_host`](FakeJobServer::add_host)) and no offer
//!   ([`add_offer`](FakeJobServer::add_offer)) could ever run is refused `no-capable-host`
//!   and nothing is recorded; a wall limit that is missing or 0 is `wall-time-not-positive`,
//!   one above the ceiling ([`set_wall_ceiling`](FakeJobServer::set_wall_ceiling))
//!   `wall-time-above-ceiling`. An id the service would not take, an image not pinned by
//!   digest, or no image without a layer (a job of `runtime` vm excepted: its guest image is its
//!   root) or with a command that is not an absolute path (the service's rule for a job whose
//!   root is its layers or its VM), is `INVALID_ARGUMENT` without a refusal. So is a VM job's
//!   mount the guest cannot make, naming its field as the service does (section 9.2 of
//!   jobscheduler's `docs/design/vm-leases-linux.md`): a target at or below `/inputs` or
//!   `/outputs`, a `COPY_ON_WRITE` mount, a second `READ_WRITE` mount, or a ninth `READ_ONLY`
//!   one. The fake holds no other rule of a VM job: it does not ask a host for `vm-mounts`,
//!   `vm.slots` or the guest image, as it asks none for `layered-rootfs`.
//! - **States are the test's to move**, one step at a time: [`place`](FakeJobServer::place),
//!   [`starting`](FakeJobServer::starting), [`run`](FakeJobServer::run),
//!   [`finish`](FakeJobServer::finish), [`fail_to_start`](FakeJobServer::fail_to_start),
//!   [`fail_to_start_with`](FakeJobServer::fail_to_start_with) (a code and its detail),
//!   [`refuse_start`](FakeJobServer::refuse_start) (with the agent's detail),
//!   [`lose`](FakeJobServer::lose), [`host_stopped`](FakeJobServer::host_stopped). Cancel of a
//!   queued job cancels it at once, and the job, having ended, answers without
//!   `cancel_requested`; of a placed, starting or running job it records the intent and the job
//!   is cancelled only at `host_stopped`; of an ended job it changes nothing. The mark is kept
//!   only until the job ends, or on a job that ends lost, as `job.proto` says and the service
//!   answers.
//! - **Results and logs are kept for the retention window** after a job ends, on the fake's
//!   own clock ([`advance`](FakeJobServer::advance); nothing here reads a clock), seven days
//!   unless [`set_retention`](FakeJobServer::set_retention) says otherwise. A job past it is
//!   `NOT_FOUND` to every call. `GetResult` of a live job is `FAILED_PRECONDITION`. What a
//!   running job writes ([`write_logs`](FakeJobServer::write_logs)) is kept as each stream's
//!   last 8 KiB and shows in the result's tails, and in `GetLogs`, once the job has ended;
//!   `GetLogs` of a live job answers its state with empty tails, as the service answers the
//!   call without a stream (the one the client makes).
//! - **Host silence shows on `GetJob`** ([`silence_host`](FakeJobServer::silence_host)) on
//!   the placed, starting and running jobs of the host, and changes no state.
//! - **A network level left unspecified is `none`**, as the released service records it: a
//!   job submitted without one is answered with `NETWORK_LEVEL_NONE`, and the two are the same
//!   job to a repeated submit.
//! - **File contents are never returned**: every job a call answers has them empty.
//! - **A callback's key is never returned either**: a job submitted with a `callback` is
//!   answered with its URL and deadline and an empty `signing_key`, and with a
//!   `callback_status` of `ARMED` while it is live and `PENDING` once it has ended. The fake
//!   sends no call. Of the service's checks at submit it keeps two, each `INVALID_ARGUMENT`
//!   with the service's text: an `https` URL, and a key of 32 to 64 bytes.
//! - **No job is retried**: every job has one attempt, answered as attempt 0 (which reads as
//!   1), with no attempt history. A `retry` policy is kept and compared, and never acted on.
//! - **A bearer token is required** on every call, else `UNAUTHENTICATED`. [`TOKEN`] is the
//!   token of the service's `default` client ([`CLIENT`]); [`add_client`](FakeJobServer::add_client)
//!   registers another, and [`revoke_client`](FakeJobServer::revoke_client) refuses one from
//!   then on. Every job a call answers names its submitter in `Job.client`, and a
//!   client sees only its own jobs, as the service's `client` role does: `GetJob`,
//!   `GetResult`, `GetLogs` and `CancelJob` of another client's job answer as an unknown job,
//!   `ListJobs` lists only the caller's jobs, and `SubmitJob` of an id another client holds
//!   is `job-id-conflict`, even for the same job.
//!
//! A [`Fault`] breaks the next call in a way a real service or network can.
//! [`calls`](FakeJobServer::calls) is every request the service handled, decoded, and
//! [`callers`](FakeJobServer::callers) the client name of each; no authorization value is in
//! either.

mod callback;
mod http;
mod service;
mod state;
mod vm_mounts;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use js_proto::v1::{
    CancelJobRequest, GetJobRequest, GetLogsRequest, GetResultRequest, Job, JobSpec,
    ListJobsRequest, StartFailureCode, SubmitJobRequest,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tonic::{Code, Status};

use crate::config::{Config, Token};
use crate::{Client, ConfigError};

use state::State;
pub use state::{CLIENT, Machine};

/// The bearer token the fake accepts.
pub const TOKEN: &str = "fake-job-server-token-0123456789abcdef";

/// How the next call goes wrong.
#[derive(Debug, Clone)]
pub enum Fault {
    /// The call is applied, then the connection is closed before the answer: the server has
    /// acted and the client has no answer.
    LoseAnswer,
    /// The call is read and logged, never answered, and not applied.
    /// [`FakeJobServer::hung`] tells when a call has taken it.
    Hang,
    /// The call is read and logged, answered with this status without details, and not
    /// applied.
    Status {
        /// The status's code.
        code: Code,
        /// The status's message.
        message: String,
    },
    /// The call is applied and answered OK with these bytes as its message.
    Answer(Bytes),
    /// The call waits this long on the Tokio clock, then is applied and answered as it is
    /// without a fault: a busy service's late answer.
    Late(Duration),
    /// The call is applied and answered with `body` as the whole response body, as it is
    /// (well-formed gRPC frames or not), then trailers of status `code`.
    Raw {
        /// The response body.
        body: Bytes,
        /// The `grpc-status` of the trailers.
        code: Code,
    },
}

/// One call the service handled, with its request as decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    /// `SubmitJob`.
    SubmitJob(Box<SubmitJobRequest>),
    /// `GetJob`.
    GetJob(GetJobRequest),
    /// `ListJobs`.
    ListJobs(ListJobsRequest),
    /// `CancelJob`.
    CancelJob(CancelJobRequest),
    /// `GetResult`.
    GetResult(GetResultRequest),
    /// `GetLogs`.
    GetLogs(GetLogsRequest),
}

/// The client of a call, as the gate found it by the bearer token and told the service in
/// the request's extensions.
#[derive(Clone, Default)]
struct Caller(String);

impl Caller {
    /// The client that made `request`.
    fn of<T>(request: &tonic::Request<T>) -> String {
        let caller: Caller = request
            .extensions()
            .get::<Caller>()
            .cloned()
            .unwrap_or_default();
        caller.0
    }
}

struct Shared {
    state: Mutex<State>,
    /// Each bearer token the fake takes, with the name of its client.
    clients: Mutex<Vec<(String, String)>>,
    /// Each fault, with the method it breaks (empty: any).
    faults: Mutex<VecDeque<(String, Fault)>>,
    /// Each call handled, with the name of the client that made it.
    calls: Mutex<Vec<(String, Call)>>,
    /// Told each time a call takes a [`Fault::Hang`].
    hung: tokio::sync::Notify,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        locked(&self.state)
    }

    fn record(&self, client: &str, call: Call) {
        locked(&self.calls).push((client.to_owned(), call));
    }

    /// The client whose token is `token`, if any.
    fn client_of(&self, token: &[u8]) -> Option<String> {
        let clients = locked(&self.clients);
        let found = clients.iter().find(|(known, _)| known.as_bytes() == token);
        found.map(|(_, name)| name.clone())
    }

    /// The first fault queued for `method` or for any method, taken off the queue.
    fn fault_for(&self, method: &str) -> Option<Fault> {
        let mut faults = locked(&self.faults);
        let at = faults
            .iter()
            .position(|(on, _)| on.is_empty() || on == method)?;
        faults.remove(at).map(|(_, fault)| fault)
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A job service on a loopback port, until it drops.
pub struct FakeJobServer {
    shared: Arc<Shared>,
    addr: SocketAddr,
    tls: bool,
    task: JoinHandle<()>,
}

impl Drop for FakeJobServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl FakeJobServer {
    /// Serves over plain HTTP/2 on a port of `127.0.0.1` the system picks.
    ///
    /// # Errors
    /// No loopback port can be bound.
    pub async fn start() -> std::io::Result<Self> {
        Self::serve(None).await
    }

    /// Serves over TLS under `config` on a port of `127.0.0.1`; [`origin`](Self::origin)
    /// names the host `localhost`, so the certificate must carry that name. The fake offers
    /// `h2` as the TLS protocol, whatever `config` says.
    ///
    /// # Errors
    /// No loopback port can be bound.
    pub async fn start_tls(config: Arc<rustls::ServerConfig>) -> std::io::Result<Self> {
        let mut config = (*config).clone();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        Self::serve(Some(acceptor)).await
    }

    async fn serve(acceptor: Option<tokio_rustls::TlsAcceptor>) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new()),
            clients: Mutex::new(vec![(TOKEN.to_owned(), CLIENT.to_owned())]),
            faults: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            hung: tokio::sync::Notify::new(),
        });
        let tls = acceptor.is_some();
        let task = tokio::spawn(http::accept_loop(listener, acceptor, Arc::clone(&shared)));
        Ok(Self {
            shared,
            addr,
            tls,
            task,
        })
    }

    /// The address clients dial.
    #[must_use]
    pub fn origin(&self) -> String {
        match self.tls {
            true => format!("https://localhost:{}", self.addr.port()),
            false => format!("http://{}", self.addr),
        }
    }

    /// The config of a client of this server, with its token and without a CA.
    ///
    /// # Errors
    /// None in practice: the origin and the token are the fake's own.
    pub fn config(&self) -> Result<Config, ConfigError> {
        self.config_with(TOKEN)
    }

    /// The config of a client of this server that presents `token`, without a CA.
    ///
    /// # Errors
    /// `token` is not one a bearer token can be.
    pub fn config_with(&self, token: &str) -> Result<Config, ConfigError> {
        Ok(Config::new(self.origin().parse()?, Token::new(token)?))
    }

    /// A client of this server (plain HTTP only).
    ///
    /// # Errors
    /// The server was started with TLS, which needs the CA: build the client from
    /// [`config`](Self::config) and `with_ca_pem`.
    pub fn client(&self) -> Result<Client, ConfigError> {
        Client::new(self.config()?)
    }

    /// A client of this server (plain HTTP only) that presents `token`.
    ///
    /// # Errors
    /// As [`client`](Self::client), or `token` is not one a bearer token can be.
    pub fn client_with(&self, token: &str) -> Result<Client, ConfigError> {
        Client::new(self.config_with(token)?)
    }

    // ---- the clock and the settings

    /// Moves the clock on; jobs whose retention window has passed are forgotten.
    pub fn advance(&self, by: Duration) {
        self.shared.state().advance(millis(by));
    }

    /// The fake's clock, in milliseconds; it starts at 0.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.shared.state().now_ms()
    }

    /// How long a job is kept after it ends (seven days until this is called).
    pub fn set_retention(&self, window: Duration) {
        self.shared.state().set_retention_ms(millis(window));
    }

    /// The most wall limit a job may ask for (one day until this is called).
    pub fn set_wall_ceiling(&self, ceiling: Duration) {
        self.shared.state().set_wall_ceiling_s(ceiling.as_secs());
    }

    // ---- what the world has

    /// Registers `token` as the bearer token of the client `name`, which then submits and
    /// sees jobs as that client. A token already registered is the client `name`'s from now
    /// on.
    pub fn add_client(&self, name: &str, token: &str) {
        let mut clients = locked(&self.shared.clients);
        clients.retain(|(known, _)| known != token);
        clients.push((token.to_owned(), name.to_owned()));
    }

    /// The service no longer accepts `token`, as when a client's credential is revoked: every
    /// call that presents it is `UNAUTHENTICATED` and handled by no client, until
    /// [`add_client`](Self::add_client) registers it again. The jobs it submitted are kept.
    /// False when no client had it.
    pub fn revoke_client(&self, token: &str) -> bool {
        let mut clients = locked(&self.shared.clients);
        let before = clients.len();
        clients.retain(|(known, _)| known != token);
        clients.len() != before
    }

    /// Adds a host, which jobs can be placed on and which admits the jobs it fits.
    pub fn add_host(&self, id: &str, machine: Machine) {
        self.shared.state().add_host(id, machine);
    }

    /// Adds a machine a provider could launch: it admits the jobs it fits, and holds none.
    pub fn add_offer(&self, machine: Machine) {
        self.shared.state().add_offer(machine);
    }

    /// The host misses its grace from now: its placed, starting and running jobs show
    /// `host_silent_since_ms`, and keep their state. False for no such host.
    pub fn silence_host(&self, host: &str) -> bool {
        self.shared.state().silence_host(host, true)
    }

    /// The host is heard again. False for no such host.
    pub fn unsilence_host(&self, host: &str) -> bool {
        self.shared.state().silence_host(host, false)
    }

    // ---- what the hosts do (each false when the job is not in the state the step needs)

    /// A queued job is placed on a host the fake has.
    pub fn place(&self, job: &str, host: &str) -> bool {
        self.shared.state().place(job, host)
    }

    /// A placed job is starting: its host's agent has the start.
    pub fn starting(&self, job: &str) -> bool {
        self.shared.state().start(job)
    }

    /// A starting job is running.
    pub fn run(&self, job: &str) -> bool {
        self.shared.state().run(job)
    }

    /// A running job writes to its standard output and error.
    pub fn write_logs(&self, job: &str, stdout: &[u8], stderr: &[u8]) -> bool {
        self.shared.state().write_logs(job, stdout, stderr)
    }

    /// A running job exits by itself with `exit_code`: succeeded for 0, failed otherwise.
    pub fn finish(&self, job: &str, exit_code: i32) -> bool {
        self.shared.state().finish(job, exit_code)
    }

    /// A running job ends because an input its host provides failed while it ran, as the
    /// service's agent reports it: failed, for reason input-failed, with the agent's `code`
    /// (such as `input-unreadable`) as the result's `input_failure`, and its own `exit_code`
    /// kept, 0 included.
    pub fn fail_inputs(&self, job: &str, exit_code: i32, code: &str) -> bool {
        self.shared.state().fail_inputs(job, exit_code, code)
    }

    /// A queued, placed or starting job fails to start with `code`.
    pub fn fail_to_start(&self, job: &str, code: StartFailureCode) -> bool {
        self.shared.state().fail_to_start(job, code)
    }

    /// A queued, placed or starting job fails to start with `code`, and every read of it shows
    /// `detail` as its start-failure detail, as the service's agent writes it (such as
    /// `input-unavailable: provider-wait: <the provider's reason>`).
    pub fn fail_to_start_with(&self, job: &str, code: StartFailureCode, detail: &str) -> bool {
        self.shared.state().fail_to_start_with(job, code, detail)
    }

    /// A queued, placed or starting job is refused by its host's agent
    /// (`AGENT_REFUSED`), with the agent's own code as the detail every read of it shows.
    pub fn refuse_start(&self, job: &str, detail: &str) -> bool {
        self.shared
            .state()
            .fail_to_start_with(job, StartFailureCode::AgentRefused, detail)
    }

    /// A job on a host is lost (the provider reads the host absent, or the host came back
    /// without it).
    pub fn lose(&self, job: &str) -> bool {
        self.shared.state().lose(job)
    }

    /// The host reports stopped a job whose cancel was asked for: it is cancelled.
    pub fn host_stopped(&self, job: &str) -> bool {
        self.shared.state().host_stopped(job)
    }

    // ---- what the test looks at

    /// Every job the fake keeps, as a read answers it (file contents empty), in the order
    /// they were recorded.
    #[must_use]
    pub fn jobs(&self) -> Vec<Job> {
        self.shared.state().jobs()
    }

    /// The name of the client that submitted the job `id`; `None` for no such job.
    #[must_use]
    pub fn submitter(&self, id: &str) -> Option<String> {
        self.shared.state().submitter(id)
    }

    /// The job `id` as it was submitted, file contents included: what its host would be
    /// sent. No call of the service answers with it.
    #[must_use]
    pub fn submitted(&self, id: &str) -> Option<JobSpec> {
        self.shared.state().submitted(id)
    }

    /// Records a job as `SubmitJob` would, without a call and without an entry in
    /// [`calls`](Self::calls): for a test that needs many jobs.
    ///
    /// # Errors
    /// The status `SubmitJob` would answer.
    pub fn record(&self, spec: JobSpec) -> Result<Job, Status> {
        self.shared.state().submit(spec)
    }

    /// Breaks the next call that arrives (after the faults already queued).
    pub fn inject(&self, fault: Fault) {
        self.inject_on("", fault);
    }

    /// Breaks the next call of `method` (such as `SubmitJob`); other calls are served as
    /// usual.
    pub fn inject_on(&self, method: &str, fault: Fault) {
        locked(&self.shared.faults).push_back((method.to_owned(), fault));
    }

    /// Waits until a call has taken a [`Fault::Hang`] (at once if one has since the last
    /// wait): the request has reached the fake and will never be answered.
    pub async fn hung(&self) {
        self.shared.hung.notified().await;
    }

    /// The next call is applied and its answer lost: [`Fault::LoseAnswer`].
    pub fn lose_next_answer(&self) {
        self.inject(Fault::LoseAnswer);
    }

    /// Every call the service read, in arrival order, with its request as decoded: the calls
    /// it handled and those a [`Fault`] answered without applying them. A call refused for its
    /// token is not here.
    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        let calls = locked(&self.shared.calls);
        calls.iter().map(|(_, call)| call.clone()).collect()
    }

    /// The name of the client that made each call of [`calls`](Self::calls), in the same
    /// order.
    #[must_use]
    pub fn callers(&self) -> Vec<String> {
        let calls = locked(&self.shared.calls);
        calls.iter().map(|(client, _)| client.clone()).collect()
    }
}

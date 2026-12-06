//! An Execute stream across a client path that stalls and then carries on, with the client
//! keeping its connection as Buck2 does, and with the stall seen through TCP.
//!
//! Buck2's remote-execution client sends an HTTP/2 PING on a connection it has read nothing
//! from for 30 s (`[buck2_re_client] grpc_keepalive_time_secs`, 30 by default), and drops the
//! connection, failing every stream on it ("h2 protocol error: error reading a body from
//! connection ... broken pipe"), when the PING's answer is not back within
//! `grpc_keepalive_timeout_secs`. The server cannot answer a PING it does not receive, so
//! what decides whether a stall breaks the stream is when the client sends its PING and how
//! long the stall keeps the answer from it.
//!
//! The stall is seen through TCP: a segment sent while the path drops every packet is lost,
//! and its sender sends it again only when its retransmission timeout passes, a timeout that
//! doubles each time ([`Path::retransmitting`]). So the bytes written during a stall cross
//! not when the path carries again but at the next retransmission after that, up to about one
//! stall later. The tests run each stall at every phase of the server's progress tick and the
//! client's PING (a stall that begins 0, 1, ... 29 s after the client last read an
//! operation), and with retransmission timeouts from Linux's least (200 ms) to TCP's initial
//! one (1 s): what a path that stalls does to a stream depends on both, and a build fails if
//! one of its streams breaks.
//!
//! Every case runs on its own paused clock, so a stall is the time the test sleeps and every
//! timer (the server's progress tick, PING and watch, the client's PING and its wait, the
//! retransmissions) runs on the same clock.

use bytes::Bytes;
use kbf_auth::Authorizers;
use kbf_front::{
    Cache, Dispatch, ExecutionService, Finished, MemoryMetaLog, Stage, Submission, Ticket,
    VerifiedBlob,
};
use kbf_meta::Retention;
use kbf_objstore::{Capabilities, KeyPrefix, MemoryStore};
use kbf_proto::google::longrunning::{Operation, operation};
use kbf_proto::reapi::execution_client::ExecutionClient;
use kbf_proto::reapi::execution_server::ExecutionServer;
use kbf_proto::reapi::{
    Action, ActionResult, Command, Directory, ExecuteRequest, ExecuteResponse, FileNode,
};
use prost::Message as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::Instant;

use super::*;

/// A case's stall phase in seconds, its first retransmission timeout, and what the client's
/// read of the stream ended with.
type Case = (u64, Duration, Result<ActionResult, String>);

/// The one operation's name.
const NAME: &str = "operations/1";

/// How long Buck2 lets a connection read nothing before it PINGs it
/// (`grpc_keepalive_time_secs`, 30 when the buckconfig does not set it).
const BUCK2_PING_INTERVAL: Duration = Duration::from_secs(30);

/// How long the farm's CI checks let Buck2 wait for a PING's answer today
/// (`grpc_keepalive_timeout_secs = 60`).
const CHECKS_PING_WAIT: Duration = Duration::from_secs(60);

/// How long a client should wait for a PING's answer for a minute's stall to keep its
/// streams in every phase: the stall, and the one more stall TCP's retransmission can add.
const PING_WAIT_FOR_A_MINUTE: Duration = Duration::from_secs(120);

/// The blips of the farm's uplink that broke CI builds lasted 25 to 35 s.
const BLIP: Duration = Duration::from_secs(35);

/// A stall a client's path should be kept across: a minute.
const MINUTE: Duration = Duration::from_secs(60);

/// The longest a retransmission timeout grows to (Linux's `TCP_RTO_MAX`).
const RTO_MAX: Duration = Duration::from_secs(120);

/// The first retransmission timeouts of the cases: Linux's least, two between, and TCP's
/// initial timeout (RFC 6298), which a connection whose round trip is not yet measured, or
/// varies widely, uses.
const RTOS: [Duration; 4] = [
    Duration::from_millis(200),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

impl Path {
    /// A path between `client` and `server`, open, that carries what is written during a
    /// stall as TCP does: at its sender's next retransmission once the path is open again,
    /// the first `rto` after the first byte it did not take, each next one twice as long
    /// after the one before.
    fn retransmitting(client: DuplexStream, server: DuplexStream, rto: Duration) -> Self {
        let (open, gate) = watch::channel(true);
        let (from_client, to_client) = tokio::io::split(client);
        let (from_server, to_server) = tokio::io::split(server);
        tokio::spawn(resending(from_client, to_server, gate.clone(), rto));
        tokio::spawn(resending(from_server, to_client, gate, rto));
        Self { open }
    }
}

/// Copies `from` to `to`; what `from` writes while `gate` is closed waits for
/// [`resent`]. At the end of `from` it ends `to`, the end waiting the same way.
async fn resending(
    mut from: ReadHalf<DuplexStream>,
    mut to: WriteHalf<DuplexStream>,
    mut gate: watch::Receiver<bool>,
    rto: Duration,
) {
    let mut chunk = vec![0; 16 * 1024];
    loop {
        let read = from.read(&mut chunk).await;
        let lost = !*gate.borrow();
        if lost && !resent(&mut gate, rto).await {
            return;
        }
        let Ok(read @ 1..) = read else {
            break;
        };
        if to.write_all(&chunk[..read]).await.is_err() {
            return;
        }
    }
    let _ = to.shutdown().await;
}

/// Waits as a TCP sender whose segment the path just lost waits to send it again: until
/// `gate` opens, and then until the first retransmission at or after that, the first `rto`
/// after now and each next one twice as long (up to [`RTO_MAX`]) after the one before.
/// False when the gate is gone.
async fn resent(gate: &mut watch::Receiver<bool>, rto: Duration) -> bool {
    let sent = Instant::now();
    if gate.wait_for(|open| *open).await.is_err() {
        return false;
    }
    let mut timeout = rto;
    let mut at = sent + timeout;
    while at < Instant::now() {
        timeout = (timeout * 2).min(RTO_MAX);
        at += timeout;
    }
    tokio::time::sleep_until(at).await;
    true
}

/// A dispatcher that runs every submitted action as the one operation, whose stage is
/// `stage`.
struct Run {
    stage: watch::Sender<Stage>,
}

impl Dispatch for Run {
    fn submit(&self, submission: Submission) -> Result<Ticket, Status> {
        Ok(Ticket {
            name: NAME.to_owned(),
            instance: submission.key.instance,
            action: submission.key.action,
            stage: self.stage.subscribe(),
        })
    }

    fn wait(&self, _: &str) -> Option<Ticket> {
        None
    }

    fn cancel(&self, _: &str) -> bool {
        false
    }
}

/// `bytes` as a blob of the CAS, and its digest as the REAPI messages name it.
fn blob(bytes: Vec<u8>) -> (VerifiedBlob, kbf_proto::reapi::Digest) {
    let blob = VerifiedBlob::hashed(Bytes::from(bytes));
    let digest = blob.digest();
    let named = kbf_proto::reapi::Digest {
        hash: digest.hash_hex(),
        size_bytes: i64::try_from(digest.size_bytes).expect("a small blob"),
    };
    (blob, named)
}

/// The result the action ends with.
fn result() -> ActionResult {
    ActionResult {
        exit_code: 0,
        stdout_raw: b"ran across the stall".to_vec(),
        ..ActionResult::default()
    }
}

/// A server with the REAPI Execution service over [`Run`], as the listeners serve it with
/// the flags' default timing, its progress tick running; a client connected to it over a
/// [`Path::retransmitting`] with `rto`, keeping its connection as Buck2 does with
/// `ping_wait`; and the client's Execute stream of an action whose blobs the CAS holds, its
/// first operation read.
struct Executing {
    path: Path,
    stage: watch::Sender<Stage>,
    stream: Streaming<Operation>,
    _closer: kbf_front::Closer,
}

impl Executing {
    async fn open(rto: Duration, ping_wait: Duration) -> Self {
        let timing = default_timing();
        let (client_end, path_client) = tokio::io::duplex(PIPE_BYTES);
        let (path_server, server_end) = tokio::io::duplex(PIPE_BYTES);
        let path = Path::retransmitting(path_client, path_server, rto);

        let (file, file_digest) = blob(b"an input".to_vec());
        let (root, root_digest) = blob(
            Directory {
                files: vec![FileNode {
                    name: "input".to_owned(),
                    digest: Some(file_digest),
                    ..FileNode::default()
                }],
                ..Directory::default()
            }
            .encode_to_vec(),
        );
        let (command, command_digest) = blob(
            Command {
                arguments: vec!["run".to_owned()],
                ..Command::default()
            }
            .encode_to_vec(),
        );
        let (action, action_digest) = blob(
            Action {
                command_digest: Some(command_digest),
                input_root_digest: Some(root_digest),
                ..Action::default()
            }
            .encode_to_vec(),
        );
        let cache = Cache::open(
            MemoryMetaLog::new(Retention::default()),
            MemoryStore::new(Capabilities::default()),
            KeyPrefix::default(),
        )
        .await
        .expect("an action cache in memory");
        cache
            .store_blobs(vec![file, root, command, action])
            .await
            .expect("the action's blobs stored");

        let (stage, _) = watch::channel(Stage::Queued);
        let (closer, closing) = kbf_front::closing();
        let (ticker, progress) = kbf_front::progress(timing.progress_interval);
        tokio::spawn(ticker.run());
        let dispatch = Arc::new(Run {
            stage: stage.clone(),
        });
        let service = ExecutionService::with_authorizers(
            Arc::new(cache),
            dispatch,
            closing,
            Arc::new(Authorizers::allow_all()),
        )
        .with_progress(progress);
        let server =
            keepalive(Server::builder(), timing).add_service(ExecutionServer::new(service));
        tokio::spawn(server.serve_with_incoming(one_connection(server_end, limit(timing))));

        let channel = Endpoint::from_static("http://kbf.test")
            .http2_keep_alive_interval(BUCK2_PING_INTERVAL)
            .keep_alive_timeout(ping_wait)
            .keep_alive_while_idle(true)
            .connect_with_connector(OnePipe(Some(client_end)))
            .await
            .expect("connected over the pipe");
        let mut stream = ExecutionClient::new(channel)
            .execute(ExecuteRequest {
                instance_name: "main".to_owned(),
                action_digest: Some(action_digest),
                ..ExecuteRequest::default()
            })
            .await
            .expect("the Execute opened")
            .into_inner();
        let first = tokio::time::timeout(HANG, stream.message())
            .await
            .expect("the first operation came")
            .expect("the stream is open");
        assert_eq!(first.map(|operation| operation.name).as_deref(), Some(NAME));
        Self {
            path,
            stage,
            stream,
            _closer: closer,
        }
    }

    /// How many streams hold the operation's stage, once the server's tasks have run with the
    /// clock where it is.
    async fn callers(&self) -> usize {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        self.stage.receiver_count()
    }
}

/// The action's result from the done operation `done`.
fn response(done: &Operation) -> Result<ActionResult, String> {
    let Some(operation::Result::Response(any)) = &done.result else {
        return Err(format!("the done operation holds no response: {done:?}"));
    };
    ExecuteResponse::decode(any.value.as_slice())
        .map_err(|e| format!("the response does not decode: {e}"))?
        .result
        .ok_or_else(|| "the response holds no result".to_owned())
}

/// Reads `stream` to its done operation, as Buck2 reads an Execute stream: the action's
/// result, or what the stream ended with instead.
async fn finish(mut stream: Streaming<Operation>) -> Result<ActionResult, String> {
    loop {
        match stream.message().await {
            Ok(Some(done)) if done.done => return response(&done),
            Ok(Some(_)) => {}
            Ok(None) => return Err("the stream ended before its result".to_owned()),
            Err(status) => return Err(status.message().to_owned()),
        }
    }
}

/// One case: an Execute stream over a path whose retransmission timeout starts at `rto`,
/// its client waiting `ping_wait` for a PING's answer, whose path stalls for `stall`
/// beginning `phase` after the client read the first operation. The action finishes in the
/// middle of the stall. What the client's read of the stream ends with.
fn across(
    stall: Duration,
    phase: Duration,
    rto: Duration,
    ping_wait: Duration,
) -> Result<ActionResult, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a runtime on a paused clock");
    runtime.block_on(async {
        let executing = Executing::open(rto, ping_wait).await;
        let reading = tokio::spawn(finish(executing.stream));
        tokio::time::sleep(phase).await;
        executing.path.stall();
        tokio::time::sleep(stall / 2).await;
        executing
            .stage
            .send_replace(Stage::Done(Finished::Ran(Box::new(result()))));
        tokio::time::sleep(stall - stall / 2).await;
        executing.path.resume();
        tokio::time::timeout(HANG, reading)
            .await
            .expect("the read neither finished nor failed")
            .expect("the read did not panic")
    })
}

/// Every case of a `stall` with a client that waits `ping_wait` for a PING's answer, and
/// what each ended with: a stall beginning each whole second of the client's PING interval
/// after its last read, with each of [`RTOS`].
fn every_phase(stall: Duration, ping_wait: Duration) -> Vec<Case> {
    let mut cases = Vec::new();
    for rto in RTOS {
        for phase in 0..BUCK2_PING_INTERVAL.as_secs() {
            let ended = across(stall, Duration::from_secs(phase), rto, ping_wait);
            cases.push((phase, rto, ended));
        }
    }
    cases
}

/// The cases of `cases` that did not end with the action's result: their phase, timeout and
/// what they ended with.
fn broken(cases: Vec<Case>) -> Vec<Case> {
    cases
        .into_iter()
        .filter(|(_, _, ended)| ended.as_ref() != Ok(&result()))
        .collect()
}

/// Catches a server whose stream a client's path stalling for as long as the farm's uplink
/// blips breaks, though Buck2 waits a minute for its PING's answer, as the farm's checks
/// configure it: every case ends with the action's result. With the progress operation sent
/// every 30 s, Buck2's PING interval, the client has read nothing for 30 s just when a
/// stall can begin, and its PING goes out at once; the 35 s stall, which TCP stretches to
/// about 63 s, keeps the answer from it past its minute, and it drops the connection.
#[test]
fn an_execute_stream_outlasts_a_blip_at_every_phase() {
    let broken = broken(every_phase(BLIP, CHECKS_PING_WAIT));
    assert_eq!(
        broken,
        Vec::new(),
        "streams broken by a {BLIP:?} stall (phase s, first retransmission timeout, end)"
    );
}

/// A client that waits two minutes for its PING's answer keeps its stream across a minute's
/// stall in every case: what the client must be set to, beside the server, for a minute.
/// Catches a server that closes the connection of a client whose path stalled for a minute
/// before the client would: the server's own limit, the PING interval and the keepalive
/// timeout, must outlast the stall and its retransmissions as well.
#[test]
fn an_execute_stream_outlasts_a_minutes_stall_with_a_two_minute_ping_wait() {
    let broken = broken(every_phase(MINUTE, PING_WAIT_FOR_A_MINUTE));
    assert_eq!(
        broken,
        Vec::new(),
        "streams broken by a {MINUTE:?} stall (phase s, first retransmission timeout, end)"
    );
}

/// The control for the rig: with the client's minute, a minute's stall breaks the stream in
/// some case, as TCP's retransmissions keep the PING's answer from it for more than the
/// minute. Without the retransmissions (a path whose bytes cross the moment it carries again)
/// the cases above would pass on any server.
#[test]
fn a_minutes_stall_breaks_a_stream_whose_client_waits_a_minute() {
    let broken = broken(every_phase(MINUTE, CHECKS_PING_WAIT));
    assert_ne!(broken, Vec::new(), "no case broke: the rig stalls nothing");
}

/// A client that is gone for good is still let go: its Execute stream, and the caller of the
/// operation it holds, stays a second before the PING interval and the keepalive timeout
/// have passed since the client was last heard, and is dropped a second after, the path still
/// silent. Then the executor's grace (`--executor-no-caller-grace-secs`) cancels the
/// operation. Catches a progress write into the dead connection taken for the client, which
/// would keep its stream and its job for ever.
#[tokio::test(start_paused = true)]
async fn a_gone_clients_execute_stream_is_dropped_at_the_keepalives_bound() {
    let timing = default_timing();
    let executing = Executing::open(RTOS[0], PING_WAIT_FOR_A_MINUTE).await;
    assert_eq!(
        executing.callers().await,
        1,
        "the open stream holds the stage"
    );
    let bound = timing.keepalive_interval + timing.keepalive_timeout;

    executing.path.stall();
    tokio::time::sleep(bound - Duration::from_secs(1)).await;
    assert_eq!(
        executing.callers().await,
        1,
        "the stream was dropped before the bound"
    );

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        executing.callers().await,
        0,
        "the server kept the gone client's stream past the bound"
    );
}

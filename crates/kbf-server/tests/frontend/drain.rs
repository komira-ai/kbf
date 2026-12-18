//! The drain sequence of a frontend over a state store (`POST /v1/frontend/drain` and a stop
//! signal, `kbf_server::sequence`): two frontends in this process over one real Postgres
//! database (the server `KBF_TEST_POSTGRES_URL` names; these tests fail without it), as the
//! tests of retire mode have them. A client plays Buck2. A frontend started here has no executor,
//! so no execution is open on it; a drain that waits for open executions is tested over the
//! in-process cell in `frontend_drain.rs`. `--drain-lb-wait` and `--drain-deadline` are given
//! as an operator gives them, but with a day of seconds, which no test lives to see run out: a
//! test ends a wait by hand (`Drain::end_lb_wait`) and follows the drain by its phase events
//! (`Drain::phases`), never by time.

use futures::FutureExt as _;
use kbf_server::api::FRONTEND_DRAIN;
use kbf_server::drain::Phase;
use tonic::Code;

use super::retire::{Member, Pair, bearer, exchange, execute_refusal, readyz};
use super::*;

/// The longest a test waits for an event: a bound that only a hang reaches.
const SAFETY: Duration = Duration::from_secs(30);

/// Both waits of the drain as long as a day.
const HELD: [&str; 2] = ["--drain-lb-wait=86400", "--drain-deadline=86400"];

/// One call to the drain endpoint of the frontend at `api`; `auth` is the header lines to
/// send besides the content type.
async fn drain_call(api: SocketAddr, method: &str, auth: &str) -> (u16, Value) {
    let request = format!(
        "{method} {FRONTEND_DRAIN} HTTP/1.1\r\nHost: kbf\r\nConnection: close\r\nContent-Type: application/json\r\n{auth}Content-Length: 0\r\n\r\n"
    );
    exchange(api, &request).await
}

/// `POST /v1/frontend/drain` with the token and no body, which answers 200.
async fn begin_drain(api: SocketAddr) -> Value {
    let (code, status) = drain_call(api, "POST", &bearer()).await;
    assert_eq!(code, 200, "{status}");
    status
}

/// Waits until the drain of `member` is in `phase`, by the events of its phases.
async fn reaches(member: &Member, phase: Phase) {
    let mut phases = member.drain.phases();
    let waiting = phases.wait_for(|now| *now == phase);
    let reached = tokio::time::timeout(SAFETY, waiting).await;
    let seen = reached.expect("the phase is reached in time");
    seen.expect("the drain is alive");
}

/// Waits until `member`'s drain has left the wait: the sequence publishes `draining` only once
/// it has closed its listeners and told each REAPI connection to go once quiet, so an Execute
/// sent after this is one the drain has had the chance to act on (`Drain::end_lb_wait` only
/// fires the event the sequence acts on).
async fn leaves_the_wait(member: &Member) {
    let mut phases = member.drain.phases();
    let waiting = phases.wait_for(|now| !matches!(now, Phase::Serving | Phase::LbWait));
    let left = tokio::time::timeout(SAFETY, waiting).await;
    let seen = left.expect("the wait is left in time");
    seen.expect("the drain is alive");
}

/// An HTTP/2 client connection to a listener, and the bytes the listener has sent on it.
struct Conn {
    stream: TcpStream,
    sent: Vec<u8>,
}

impl Conn {
    /// A connection to `addr` that has said HTTP/2 without negotiating it (the connection
    /// preface and an empty SETTINGS frame), as an h2c client does, and has waited for the
    /// listener's own SETTINGS frame: the listener has accepted it and serves HTTP/2 on it.
    async fn open(addr: SocketAddr) -> Self {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let mut preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        preface.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        stream.write_all(&preface).await.expect("send the preface");
        let mut conn = Self {
            stream,
            sent: Vec::new(),
        };
        conn.receives(SETTINGS).await;
        conn
    }

    /// Whether a GOAWAY frame is among the bytes the listener has sent by now: a look that
    /// takes in what has arrived and does not wait.
    fn goaway_so_far(&mut self) -> bool {
        let mut chunk = [0_u8; 1024];
        while let Some(Ok(read @ 1..)) = self.stream.read(&mut chunk).now_or_never() {
            self.sent.extend_from_slice(&chunk[..read]);
        }
        frame_types(&self.sent).contains(&GOAWAY)
    }

    /// Waits until the listener has sent a frame of type `kind` on this connection.
    async fn receives(&mut self, kind: u8) {
        let reading = async {
            let mut chunk = [0_u8; 1024];
            while !frame_types(&self.sent).contains(&kind) {
                let read = self.stream.read(&mut chunk).await.expect("read");
                assert_ne!(read, 0, "the connection closed before the frame was sent");
                self.sent.extend_from_slice(&chunk[..read]);
            }
        };
        let sent = tokio::time::timeout(SAFETY, reading).await;
        sent.expect("the frame is sent in time");
    }

    /// Waits until the listener has sent a GOAWAY frame on this connection.
    async fn goaway(&mut self) {
        self.receives(GOAWAY).await;
    }
}

/// The types of the HTTP/2 frames in `bytes`: a frame is a head of nine bytes, the first
/// three the length of the payload and the fourth its type, and the payload.
fn frame_types(mut bytes: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    while let [a, b, c, kind, _, _, _, _, _, rest @ ..] = bytes {
        let length = usize::try_from(u32::from_be_bytes([0, *a, *b, *c])).unwrap_or(usize::MAX);
        types.push(*kind);
        bytes = rest.get(length..).unwrap_or_default();
    }
    types
}

/// The type of a SETTINGS frame.
const SETTINGS: u8 = 4;

/// The type of a GOAWAY frame.
const GOAWAY: u8 = 7;

/// Asserts that a new Execute of `job` on `client`, sent once the wait is over on the
/// connection `client` already holds, reaches the frontend's Execution service and is answered
/// by it: these frontends run no executor, so the service answers FAILED_PRECONDITION naming
/// that. A drain that refused it (UNAVAILABLE, `the server is draining`), or a GOAWAY on the
/// connection that lost it in the client (CANCELLED) or ended it (INTERNAL), fails, and the
/// whole status is printed. A load balancer moves only new connections, so the call can reach
/// no other frontend.
async fn assert_served_after_the_wait(client: &Client, job: &Job) {
    let answered = execute_refusal(client, job).await;
    let answered = answered.expect("an Execute answered with no executor to run it");
    assert_eq!(
        answered.code(),
        Code::FailedPrecondition,
        "a new Execute on a connection held through the drain was not served: {answered:?}"
    );
    assert!(
        answered.message().contains("runs no executor"),
        "{answered:?}"
    );
}

/// A ByteStream write on `client`'s connection with its first chunk sent and the rest held back:
/// a call kept open on the connection, as a client in the middle of a build keeps one, so the
/// drain does not send the connection GOAWAY while it is held. Dropping the sender ends it.
async fn hold_a_call(
    client: &Client,
) -> (
    futures::channel::mpsc::Sender<kbf_proto::google::bytestream::WriteRequest>,
    tokio::task::JoinHandle<()>,
) {
    use futures::SinkExt as _;
    use kbf_proto::google::bytestream::WriteRequest;
    use kbf_proto::google::bytestream::byte_stream_client::ByteStreamClient;

    let held = support::Blob::new(vec![3_u8; 1024]);
    let (mut chunks, sent) = futures::channel::mpsc::channel::<WriteRequest>(2);
    let mut bytestream = ByteStreamClient::new(client.channel());
    let writing = tokio::spawn(async move {
        let _ = bytestream.write(sent).await;
    });
    let resource = format!("uploads/held/blobs/{}/1024", held.digest.hash_hex());
    let first = WriteRequest {
        resource_name: resource,
        data: held.data[..512].to_vec(),
        ..Default::default()
    };
    chunks.send(first).await.expect("the first chunk is sent");
    (chunks, writing)
}

/// Asserts that in the wait the frontend answers `/readyz` 503 at once and serves on (a unary
/// call is answered), that when the wait is ended a new Execute on the connection the client
/// holds, with an upload of its still open, is served, and that the frontend, once the upload
/// has ended and nothing is open, exits 0 while the client still holds its connection (sent
/// GOAWAY once quiet).
///
/// Catches a drain that refuses the new work of a client whose connection stays with it after
/// the wait: the action fails as an internal error in Buck2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_serves_unary_calls_and_its_end_still_serves_held_connections() {
    let pair = Pair::start_with("drain-wait", &HELD).await;
    let a = &pair.a;
    let client = a.client().await;
    let (first, second) = (
        Job::new("asked in the wait", &[]),
        Job::new("sent after the wait", &[]),
    );
    for job in [&first, &second] {
        client.upload(&job.blobs()).await;
    }
    assert_eq!(a.drain.phase(), Phase::Serving);

    let begun = begin_drain(a.api).await;
    assert_eq!(begun["phase"], "lb_wait", "{begun}");
    assert_eq!(begun["draining"], true, "{begun}");
    assert_eq!(a.drain.phase(), Phase::LbWait, "ended on its own");
    assert_eq!(readyz(a.api).await, 503, "ready in the wait");
    assert!(
        client.holds(&first.action).await,
        "a unary call in the wait"
    );

    let (held, writing) = hold_a_call(&client).await;
    a.drain.end_lb_wait();
    leaves_the_wait(a).await;
    assert_served_after_the_wait(&client, &second).await;
    drop(held);
    tokio::time::timeout(SAFETY, writing)
        .await
        .expect("the held write ends")
        .expect("its task");
    a.exits().await;
    drop(client);
    pair.stop().await;
}

/// Asserts that a stop signal runs the same sequence: `/readyz` answers 503 once the phase
/// is `lb_wait` while a unary call is answered, a new Execute on the connection the client
/// holds, with an upload of its still open, is served after the wait is ended, and the
/// frontend exits 0 once it has nothing open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_signal_runs_the_same_sequence() {
    let mut pair = Pair::start_with("drain-signal", &HELD).await;
    let a = &pair.a;
    let client = a.client().await;
    let (first, second) = (
        Job::new("asked in the wait", &[]),
        Job::new("sent after the wait", &[]),
    );
    for job in [&first, &second] {
        client.upload(&job.blobs()).await;
    }

    pair.a.signal();
    let a = &pair.a;
    // The signal is taken by the serving task, which answers not ready before it says the
    // phase is the wait.
    reaches(a, Phase::LbWait).await;
    assert_eq!(readyz(a.api).await, 503, "ready after the signal");
    assert!(
        client.holds(&first.action).await,
        "a unary call in the wait"
    );

    let (held, writing) = hold_a_call(&client).await;
    a.drain.end_lb_wait();
    leaves_the_wait(a).await;
    assert_served_after_the_wait(&client, &second).await;
    drop(held);
    tokio::time::timeout(SAFETY, writing)
        .await
        .expect("the held write ends")
        .expect("its task");
    a.exits().await;
    drop(client);
    pair.stop().await;
}

/// Asserts that every listener is sent GOAWAY, and none before the wait is over: an HTTP/2
/// client on the REAPI listener, one on the worker listener and one on the operator API have
/// been sent no GOAWAY in the wait, whose phase is `lb_wait` and whose listeners all still
/// accept; and each is sent one once the wait is ended (the REAPI connection, which has no
/// call open, once it has been quiet for a moment).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_listener_is_sent_goaway_when_the_wait_ends() {
    let pair = Pair::start_with("drain-goaway", &HELD).await;
    let a = &pair.a;
    let client = a.client().await;
    let mut open = [
        Conn::open(a.reapi).await,
        Conn::open(a.worker).await,
        Conn::open(a.api).await,
    ];

    begin_drain(a.api).await;
    assert_eq!(a.drain.phase(), Phase::LbWait, "ended on its own");
    // A new connection to each listener is accepted and answered in the wait; the look at
    // the first ones below is made after these round trips.
    for listener in [a.reapi, a.worker, a.api] {
        Conn::open(listener).await;
    }
    let [reapi, worker, operator] = &mut open;
    let early = [
        reapi.goaway_so_far(),
        worker.goaway_so_far(),
        operator.goaway_so_far(),
    ];
    assert_eq!(early, [false, false, false], "GOAWAY in the wait");

    a.drain.end_lb_wait();
    tokio::join!(reapi.goaway(), worker.goaway(), operator.goaway());

    drop(open);
    a.exits().await;
    drop(client);
    pair.stop().await;
}

/// The value of the gauge `name` on the `/metrics` page of the operator API at `api`.
async fn gauge(api: SocketAddr, name: &str) -> u64 {
    let (code, page) = get_text(api, "/metrics").await;
    assert_eq!(code, 200, "{page}");
    let prefix = format!("{name} ");
    page.lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or_else(|| panic!("no gauge {name} on the page"))
}

/// Catches a frontend whose REAPI calls are not counted for the drain to wait on (the count
/// that `kbf_server::sequence`'s own tests drive by hand): a ByteStream write with its first
/// half sent, on a frontend started as `kbf frontend` starts, is in `kbf_front_open_calls`; a
/// drain begun and past its wait leaves it open; the rest of the write is then taken and
/// answered whole, the drain goes on to close and the frontend exits, and the blob is readable
/// through the other frontend.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_in_flight_is_counted_for_the_drain_and_lands_whole() {
    use futures::SinkExt as _;
    use kbf_proto::google::bytestream::WriteRequest;
    use kbf_proto::google::bytestream::byte_stream_client::ByteStreamClient;

    let pair = Pair::start_with("drain-upload", &HELD).await;
    let a = &pair.a;
    let client = a.client().await;
    assert_eq!(gauge(a.api, "kbf_front_open_calls").await, 0);
    let upload = support::Blob::new(vec![7_u8; 64 << 10]);
    let blob = &upload.data;
    let resource = format!(
        "uploads/u/blobs/{}/{}",
        upload.digest.hash_hex(),
        blob.len()
    );
    let (mut chunks, sent) = futures::channel::mpsc::channel::<WriteRequest>(2);
    let mut bytestream = ByteStreamClient::new(client.channel());
    let writing = tokio::spawn(async move { bytestream.write(sent).await });
    let half = blob.len() / 2;
    chunks
        .send(WriteRequest {
            resource_name: resource.clone(),
            data: blob[..half].to_vec(),
            ..Default::default()
        })
        .await
        .expect("the first half is sent");
    let counted = async {
        while gauge(a.api, "kbf_front_open_calls").await == 0 {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(SAFETY, counted)
        .await
        .expect("the write is counted");

    begin_drain(a.api).await;
    a.drain.end_lb_wait();
    leaves_the_wait(a).await;
    assert_eq!(
        a.drain.phase(),
        Phase::Draining,
        "stood down over an upload"
    );

    chunks
        .send(WriteRequest {
            write_offset: i64::try_from(half).expect("a size"),
            data: blob[half..].to_vec(),
            finish_write: true,
            ..Default::default()
        })
        .await
        .expect("the second half is sent");
    drop(chunks);
    let written = writing.await.expect("the write's task");
    let committed = written.expect("the upload is answered").into_inner();
    assert_eq!(
        committed.committed_size,
        i64::try_from(blob.len()).expect("a size")
    );
    reaches(a, Phase::Closing).await;
    a.exits().await;

    let other = pair.b.client().await;
    assert!(other.holds(&upload).await, "the upload did not land");
    drop((client, other));
    pair.stop().await;
}

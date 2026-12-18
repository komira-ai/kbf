//! The REAPI listener served one connection at a time ([`serve`]): when a connection is sent
//! GOAWAY. The wait for a quiet connection is run on the paused clock; the listener is run on
//! loopback with a ByteStream service whose `Read` stays open until the test opens its gate,
//! as an Execute stays open while its action runs.

use std::net::SocketAddr;
use std::pin::pin;

use futures::{FutureExt as _, StreamExt as _};
use kbf_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use kbf_proto::google::bytestream::byte_stream_server::{ByteStream, ByteStreamServer};
use kbf_proto::google::bytestream::{
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, ReadResponse, WriteRequest,
    WriteResponse,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response, Streaming};

use super::*;
use crate::listen::{Binder, Latch, Socket};
use crate::serve::StreamTiming;

/// A bound only a hang reaches.
const SAFETY: Duration = Duration::from_secs(30);

/// A quiet time no test lives to see pass: only a GOAWAY to every connection closes one.
const NEVER: Duration = Duration::from_secs(24 * 60 * 60);

/// The quiet time the paused clock runs.
const QUIET_TEST: Duration = Duration::from_secs(2);

/// Whether `future` has completed, polled once now.
fn done<F: Future + Unpin>(future: &mut F) -> bool {
    future.now_or_never().is_some()
}

/// Asserts that a connection is quiet only once no call has been open on it for the quiet
/// time: not while a call is open, however long; not when a call begins and ends within the
/// quiet time, which then runs again from that call's end; and at once when it has passed.
///
/// Catches a connection sent GOAWAY while a call is open, or in the gap between two calls of a
/// client that is still working: the client's next call on it would be lost.
#[tokio::test(start_paused = true)]
async fn a_connection_is_quiet_once_no_call_has_been_open_for_the_quiet_time() {
    let calls = Calls::default();
    let first = calls.begin();
    let mut quiet = pin!(calls.quiet_for(QUIET_TEST));
    assert!(!done(&mut quiet));
    tokio::time::advance(NEVER).await;
    assert!(!done(&mut quiet), "quiet with a call open");

    drop(first);
    assert_eq!(
        *calls.0.borrow(),
        Census { open: 0, begun: 1 },
        "the call is not counted as ended"
    );
    assert!(!done(&mut quiet), "quiet the moment the call ended");
    tokio::time::advance(QUIET_TEST / 2).await;
    assert!(!done(&mut quiet));
    drop(calls.begin());
    assert!(!done(&mut quiet), "a call in the quiet time is not seen");
    tokio::time::advance(QUIET_TEST - Duration::from_millis(1)).await;
    assert!(
        !done(&mut quiet),
        "the quiet time ran from the first call's end, not the second's"
    );
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(done(&mut quiet), "not quiet once the quiet time passed");
}

/// Asserts when one connection is to be sent GOAWAY: never while neither signal is given,
/// however quiet it is; after the drain's signal, not while a call is open but once it has
/// been quiet for the quiet time; and on the signal for every connection at once, with a call
/// open.
///
/// Catches a connection sent GOAWAY before the drain asks, one sent GOAWAY by the drain with a
/// call open, and a hard stop that waits for a connection's calls before its GOAWAY.
#[tokio::test(start_paused = true)]
async fn a_connection_is_sent_goaway_once_quiet_after_the_drain_or_at_once_by_a_hard_stop() {
    let (everyone, idle) = (Stop::new(), Stop::new());
    let ends = || Ends {
        everyone: everyone.clone(),
        idle: idle.clone(),
        quiet: QUIET_TEST,
    };

    let calls = Calls::default();
    let mut ended = pin!(ends().of(calls.clone()));
    tokio::time::advance(NEVER).await;
    assert!(!done(&mut ended), "GOAWAY before the drain");
    let call = calls.begin();
    idle.fire();
    assert!(!done(&mut ended));
    tokio::time::advance(NEVER).await;
    assert!(!done(&mut ended), "GOAWAY with a call open");
    drop(call);
    assert!(!done(&mut ended), "GOAWAY the moment the call ended");
    tokio::time::advance(QUIET_TEST).await;
    assert!(done(&mut ended), "no GOAWAY once quiet");

    let busy = Calls::default();
    let _open = busy.begin();
    let mut stopped = pin!(ends().of(busy));
    assert!(!done(&mut stopped));
    everyone.fire();
    assert!(done(&mut stopped), "the hard stop waited for a call");
}

/// A ByteStream service whose `Read` answers once its gate is open, and whose
/// `QueryWriteStatus` answers at once (after one turn of the runtime).
#[derive(Clone)]
struct Gated {
    gate: watch::Receiver<bool>,
}

#[tonic::async_trait]
impl ByteStream for Gated {
    type ReadStream = futures::stream::BoxStream<'static, Result<ReadResponse, Status>>;

    async fn read(&self, _: Request<ReadRequest>) -> Result<Response<Self::ReadStream>, Status> {
        let mut gate = self.gate.clone();
        let answer = async move {
            let _ = gate.wait_for(|open| *open).await;
            Ok(ReadResponse {
                data: b"answered".to_vec(),
            })
        };
        Ok(Response::new(futures::stream::once(answer).boxed()))
    }

    async fn write(
        &self,
        _: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        Err(Status::unimplemented("not here"))
    }

    async fn query_write_status(
        &self,
        _: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        tokio::task::yield_now().await;
        Ok(Response::new(QueryWriteStatusResponse {
            committed_size: 7,
            complete: true,
        }))
    }
}

/// A REAPI listener served by [`serve`] on loopback, and its handles.
struct Rig {
    addr: SocketAddr,
    latch: Latch,
    all: Option<oneshot::Sender<()>>,
    idle: Stop,
    gate: watch::Sender<bool>,
    served: JoinHandle<()>,
}

impl Rig {
    /// A listener whose connections are sent GOAWAY `quiet` after the drain's signal. With
    /// `refused`, the first thing the listener gives is a failed accept.
    fn start(quiet: Duration, refused: Option<io::Error>) -> Self {
        let any: SocketAddr = "127.0.0.1:0".parse().expect("an address");
        let socket = Socket::bind(any, &Binder::new()).expect("bind");
        let addr = socket.local;
        let (incoming, latch) = socket.grpc(None).expect("registered");
        let watched = crate::conn_watch::watched(incoming, StreamTiming::default());
        let failed = futures::stream::iter(refused.map(Err));
        let accepted: Accepted = Box::pin(failed.chain(watched));
        let (gate, open) = watch::channel(false);
        let routes = Routes::new(ByteStreamServer::new(Gated { gate: open }));
        let server: ReapiServer = Server::builder().layer(ProxyAuthLayer::new(None));
        let (all, told) = oneshot::channel();
        let idle = Stop::new();
        let goaway = Goaway {
            all: told,
            idle: idle.clone(),
            quiet,
        };
        let served = tokio::spawn(serve(server, routes, accepted, goaway));
        Self {
            addr,
            latch,
            all: Some(all),
            idle,
            gate,
            served,
        }
    }

    /// A client on a connection of its own.
    async fn client(&self) -> ByteStreamClient<Channel> {
        let endpoint = Endpoint::from_shared(format!("http://{}", self.addr)).expect("a uri");
        ByteStreamClient::new(endpoint.connect().await.expect("connected"))
    }

    /// Waits, bounded, until the listener is done: it is closed and every connection closed.
    async fn served(self) {
        let ended = timeout(SAFETY, self.served).await;
        ended.expect("served to its end in time").expect("no panic");
    }
}

/// A `Read` on `client`, open until the gate of its rig opens.
async fn held(client: &mut ByteStreamClient<Channel>) -> Streaming<ReadResponse> {
    let opened = client.read(ReadRequest::default()).await;
    opened.expect("the read is taken").into_inner()
}

/// Asserts that a `QueryWriteStatus` on `client` is answered.
async fn answers(client: &mut ByteStreamClient<Channel>, what: &str) {
    let asked = client.query_write_status(QueryWriteStatusRequest::default());
    let answer = timeout(SAFETY, asked).await.expect("answered in time");
    let answer = answer.unwrap_or_else(|status| panic!("{what}: {status:?}"));
    assert!(answer.into_inner().complete, "{what}");
}

/// Reads `read` to its end: one message, then the end of the stream with no error.
async fn read_to_its_end(read: &mut Streaming<ReadResponse>) {
    let first = timeout(SAFETY, read.message()).await.expect("in time");
    let first = first.expect("no error").expect("a message");
    assert_eq!(first.data, b"answered");
    let end = timeout(SAFETY, read.message()).await.expect("in time");
    assert!(end.expect("no error").is_none(), "a second message");
}

/// Asserts that once the drain's signal is given and the listener closed, a connection with a
/// call open goes on serving: a new call on it is answered, and the open call too; that the
/// listener takes no new connection; and that the connection, once it has no call open and
/// is quiet, is sent GOAWAY and closes, which ends the listener.
///
/// Catches the defect of a frontend update that failed new Executes: a connection with a call
/// open sent GOAWAY, or its new calls refused, when the drain began. Its client's next call is
/// lost, and a client that holds all its connections to the old frontend loses each attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_connection_serves_new_calls_after_the_drain_and_closes_once_quiet() {
    let rig = Rig::start(Duration::ZERO, None);
    let mut client = rig.client().await;
    let mut read = held(&mut client).await;

    rig.idle.fire();
    rig.latch.close();
    answers(&mut client, "a call after the drain began").await;
    assert!(
        TcpStream::connect(rig.addr).await.is_err(),
        "a new connection was taken after the listener closed"
    );
    assert!(!rig.served.is_finished(), "ended with a call open");

    rig.gate.send_replace(true);
    read_to_its_end(&mut read).await;
    rig.served().await;
}

/// Asserts that the signal for every connection (the hard stop) sends GOAWAY to a connection
/// with a call open, and to a quiet one, with no quiet time and no drain signal: the open call
/// is still answered, and both connections then close, which ends the listener once it is
/// closed.
///
/// Catches a hard stop that does not reach the connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hard_stop_sends_every_connection_goaway() {
    let mut rig = Rig::start(NEVER, None);
    let mut busy = rig.client().await;
    let mut read = held(&mut busy).await;
    let mut quiet = rig.client().await;
    answers(&mut quiet, "a call before the stop").await;

    rig.all
        .take()
        .expect("held")
        .send(())
        .expect("the listener listens");
    rig.latch.close();
    rig.gate.send_replace(true);
    read_to_its_end(&mut read).await;
    rig.served().await;
}

/// Asserts that an accept that failed is passed over and the listener goes on: a client then
/// connects and is answered; and that a dropped signal for every connection counts as given,
/// so the listener ends once it is closed.
///
/// Catches a listener that ends at a failed accept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_accept_is_passed_over() {
    let mut rig = Rig::start(NEVER, Some(io::Error::other("no file descriptor left")));
    let mut client = rig.client().await;
    answers(&mut client, "a call after a failed accept").await;

    drop(rig.all.take());
    rig.latch.close();
    rig.served().await;
}

/// Asserts that a held connection reads and writes through to its socket, plain and vectored,
/// flushes, shuts down, says what the socket says of itself, and tells its drop.
#[tokio::test]
async fn a_held_connection_is_its_socket_and_tells_its_drop() {
    let any: SocketAddr = "127.0.0.1:0".parse().expect("an address");
    let socket = Socket::bind(any, &Binder::new()).expect("bind");
    let addr = socket.local;
    let (incoming, _latch) = socket.grpc(None).expect("registered");
    let mut incoming = crate::conn_watch::watched(incoming, StreamTiming::default()).boxed();
    let mut client = TcpStream::connect(addr).await.expect("connect");
    let accepted = timeout(SAFETY, incoming.next()).await.expect("in time");
    let accepted = accepted.expect("a connection").expect("accepted");
    let (mut conn, mut gone) = Held::new(accepted);

    let info = conn.connect_info();
    assert_eq!(info.tcp.remote_addr, client.local_addr().ok());
    assert!(conn.is_write_vectored(), "a TCP socket writes vectored");
    conn.write_all(b"plain ").await.expect("write");
    let vectored = [io::IoSlice::new(b"vec"), io::IoSlice::new(b"tored")];
    let wrote = conn
        .write_vectored(&vectored)
        .await
        .expect("write vectored");
    conn.flush().await.expect("flush");
    conn.shutdown().await.expect("shutdown");
    let mut got = Vec::new();
    client.read_to_end(&mut got).await.expect("read");
    assert_eq!(got, b"plain vectored"[..6 + wrote]);

    client.write_all(b"back").await.expect("write back");
    let mut back = [0_u8; 4];
    conn.read_exact(&mut back).await.expect("read back");
    assert_eq!(&back, b"back");

    assert!(gone.try_recv().is_err(), "told gone while held");
    drop(conn);
    assert!(gone.await.is_err(), "not told of the drop");
}

/// Asserts that a counted answer with no body (what the proxy check answers a call it refuses
/// with) is at its end, sized empty and counts no call.
#[test]
fn an_empty_counted_answer_is_at_its_end() {
    let empty = Counted::default();
    assert!(empty.is_end_stream());
    assert_eq!(empty.size_hint().exact(), Some(0));
    assert!(empty.call.is_none());
}

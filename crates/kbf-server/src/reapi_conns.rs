//! The frontend's REAPI listener, served one connection at a time, so that each connection is
//! sent GOAWAY when it has no call open and not when another connection's turn comes.
//!
//! A client keeps its HTTP/2 connections for as long as it runs, and a load balancer that
//! passes TCP through (Envoy in front of a Swarm service) moves only new connections to the
//! frontend that is ready. So the connections a client holds to a frontend that drains stay
//! with it, and every call the client makes on them goes there. A GOAWAY sent on a connection
//! with a call open loses the client's next call on it: hyper's client (Buck2's, through
//! tonic) learns of the GOAWAY only when it hands that connection a call, and it drops that
//! call unsent and fails it CANCELLED, `connection closed`. Only then does it connect again,
//! for the call after. Buck2 keeps a pool of connections and makes a failed start again on the
//! next connection of the pool. When every connection of the pool has been sent GOAWAY at once,
//! each of its five attempts meets one that was, and the action fails without having run.
//!
//! So the drain of a frontend over a state store ([`crate::sequence`], step 3) sends no
//! connection GOAWAY while a call is open on it. Each connection is sent GOAWAY once it has had
//! no call open for [`QUIET`], and until then it serves every call, a new Execute included. A
//! connection that has no call open when it is sent GOAWAY closes at once. The client's next
//! call then goes out on a new connection, which the load balancer gives to a frontend that is
//! ready. The operator's hard stop, and the plain drain of a frontend with no other frontend to
//! hand its work to, send every connection GOAWAY at once ([`crate::drain::Drain::begin`]).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt as _};
use http_body::{Body as HttpBody, Frame, SizeHint};
use kbf_tls::Conn;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinSet;
use tonic::Status;
use tonic::body::Body;
use tonic::codegen::http;
use tonic::service::Routes;
use tonic::transport::Server;
use tonic::transport::server::Connected;
use tower_layer::{Identity, Stack};
use tower_service::Service;

use crate::conn_watch::Watched;
use crate::proxy_auth::ProxyAuthLayer;
use crate::serve::AbortOnDrop;
use crate::stop::Stop;

/// How long a connection of a draining frontend must have had no call open before it is sent
/// GOAWAY. Longer than the gap between two calls a client makes one after the other (an
/// action's uploads, its Execute, the download of its outputs), so a connection whose client
/// is in the middle of a build is not sent GOAWAY between two of its calls: a call sent in the
/// instant the GOAWAY is sent is served, but the client's next call on the connection is lost
/// while that call is open, as above.
pub(crate) const QUIET: Duration = Duration::from_secs(2);

/// The REAPI listener's server, before it is given its routes: its HTTP/2 settings and the
/// proxy check ([`ProxyAuthLayer`]).
pub(crate) type ReapiServer = Server<Stack<ProxyAuthLayer, Identity>>;

/// The connections the listener accepts, as [`crate::conn_watch::watched`] gives them.
pub(crate) type Accepted = Pin<Box<dyn Stream<Item = io::Result<Watched<Conn>>> + Send>>;

/// What sends the connections GOAWAY.
pub(crate) struct Goaway {
    /// Every connection at once, as soon as it completes (or its sender is dropped): the hard
    /// stop, and the drain of a frontend with no other to hand its work to.
    pub all: oneshot::Receiver<()>,
    /// From when it is given, each connection once it has had no call open for `quiet`: the
    /// drain sequence's step 3.
    pub idle: Stop,
    /// How long a connection must have had no call open, from `idle` on ([`QUIET`]).
    pub quiet: Duration,
}

impl Goaway {
    /// GOAWAY to every connection on `all`, and to each once quiet for [`QUIET`] from `idle`.
    pub(crate) const fn new(all: oneshot::Receiver<()>, idle: Stop) -> Self {
        Self {
            all,
            idle,
            quiet: QUIET,
        }
    }
}

/// Serves `routes` with `server` on each connection of `incoming`, each on its own, until
/// `incoming` ends (the listener is closed) and every connection has closed. A connection is
/// sent GOAWAY when `goaway` says, and closes once it has answered its calls; nothing else
/// here closes one.
pub(crate) async fn serve(
    server: ReapiServer,
    routes: Routes,
    mut incoming: Accepted,
    goaway: Goaway,
) {
    let Goaway { all, idle, quiet } = goaway;
    let routes = routes.prepare();
    let everyone = Stop::new();
    let told = everyone.clone();
    let _relay = AbortOnDrop(
        tokio::spawn(async move {
            let _ = all.await;
            told.fire();
        })
        .abort_handle(),
    );
    let mut connections = JoinSet::new();
    let mut accepting = true;
    while accepting || !connections.is_empty() {
        tokio::select! {
            accepted = incoming.next(), if accepting => match accepted {
                Some(Ok(io)) => {
                    let ends = Ends {
                        everyone: everyone.clone(),
                        idle: idle.clone(),
                        quiet,
                    };
                    connections.spawn(connection(server.clone(), routes.clone(), io, ends));
                }
                // An accept that failed ends no connection and not the listener, as it does
                // not in tonic's own loop.
                Some(Err(error)) => tracing::debug!(%error, "a REAPI connection was not accepted"),
                None => accepting = false,
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

/// When one connection is sent GOAWAY.
struct Ends {
    everyone: Stop,
    idle: Stop,
    quiet: Duration,
}

impl Ends {
    /// Completes when the connection whose calls are `calls` is to be sent GOAWAY: when every
    /// connection is, or once `idle` is given and the connection has had no call open for
    /// `quiet`.
    async fn of(self, calls: Calls) {
        let Self {
            everyone,
            idle,
            quiet,
        } = self;
        tokio::select! {
            () = everyone.fired() => {}
            () = async {
                idle.fired().await;
                calls.quiet_for(quiet).await;
            } => {}
        }
    }
}

/// Serves one connection, `io`, until it has closed. Its own server is a copy of `server`, so
/// its GOAWAY is its own; the server's stream of connections holds `io` and then nothing until
/// the connection is dropped, since the end of that stream is what tells a server to send its
/// connections GOAWAY.
async fn connection(server: ReapiServer, routes: Routes, io: Watched<Conn>, ends: Ends) {
    let calls = Calls::default();
    let (held, gone) = Held::new(io);
    let incoming = futures::stream::once(std::future::ready(Ok::<_, io::Error>(held)))
        .chain(futures::stream::once(gone).filter_map(|_| std::future::ready(None)));
    let service = Count {
        inner: routes,
        calls: calls.clone(),
    };
    // The one error of the call is a service that cannot be made for the connection, and the
    // service here is a clone, which cannot fail.
    let _ = server
        .serve_with_incoming_shutdown(service, incoming, ends.of(calls))
        .await;
}

/// How many calls one connection has open, and how many it has begun.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Census {
    open: u64,
    begun: u64,
}

/// The calls of one connection: counted as they begin, and as they end, which is when the last
/// frame of the answer has been handed to the connection (or the call was dropped).
#[derive(Clone, Debug, Default)]
struct Calls(Arc<watch::Sender<Census>>);

impl Calls {
    /// Counts a call that begins, until the [`Call`] returned is dropped.
    fn begin(&self) -> Call {
        self.0.send_modify(|census| {
            census.open += 1;
            census.begun += 1;
        });
        Call(self.clone())
    }

    /// Completes once no call has been open for `quiet`: a call that begins in that time
    /// begins the wait again from the moment the calls open are done.
    async fn quiet_for(&self, quiet: Duration) {
        let mut census = self.0.subscribe();
        loop {
            // The sender is `self`, alive for as long as this waits, so the waits end only on
            // a change.
            let begun = census
                .wait_for(|now| now.open == 0)
                .await
                .map_or(0, |now| now.begun);
            // A call that began is looked at first: the quiet time and a call that begins as
            // it runs out may both be ready at one poll, and the call wins.
            tokio::select! {
                biased;
                _ = census.wait_for(|now| now.begun != begun) => {}
                () = tokio::time::sleep(quiet) => return,
            }
        }
    }
}

/// One call of a connection, counted open until it is dropped.
#[derive(Debug)]
struct Call(Calls);

impl Drop for Call {
    fn drop(&mut self) {
        (self.0).0.send_modify(|census| census.open -= 1);
    }
}

/// The REAPI routes, each call of which is counted in `calls` from when it begins until its
/// answer has been sent ([`Counted`]).
#[derive(Clone)]
struct Count {
    inner: Routes,
    calls: Calls,
}

impl Service<http::Request<Body>> for Count {
    type Response = http::Response<Counted>;
    type Error = std::convert::Infallible;
    type Future = Counting<<Routes as Service<http::Request<Body>>>::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Service::<http::Request<Body>>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        Counting {
            call: Some(self.calls.begin()),
            future: Box::pin(self.inner.call(request)),
        }
    }
}

/// The answer of a counted call, still counted: the call stays open until the answer's body
/// is.
struct Counting<F> {
    call: Option<Call>,
    future: Pin<Box<F>>,
}

impl<F> Future for Counting<F>
where
    F: Future<Output = Result<http::Response<Body>, std::convert::Infallible>>,
{
    type Output = Result<http::Response<Counted>, std::convert::Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let answered = std::task::ready!(this.future.as_mut().poll(cx));
        let call = this.call.take();
        Poll::Ready(answered.map(|response| response.map(|body| Counted { body, _call: call })))
    }
}

/// The body of a counted call's answer: the call is counted open until it is dropped, which
/// the connection does once it has handed on the body's last frame, or the stream has ended.
#[derive(Default)]
pub(crate) struct Counted {
    body: Body,
    /// Held only to be dropped with the answer.
    _call: Option<Call>,
}

impl HttpBody for Counted {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        Pin::new(&mut self.get_mut().body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A served connection, `io`, whose drop is told to the receiver [`Held::new`] gives.
struct Held {
    io: Watched<Conn>,
    _gone: oneshot::Sender<()>,
}

impl Held {
    /// `io`, and the receiver that completes (with an error) when it is dropped.
    fn new(io: Watched<Conn>) -> (Self, oneshot::Receiver<()>) {
        let (gone, dropped) = oneshot::channel();
        (Self { io, _gone: gone }, dropped)
    }
}

impl AsyncRead for Held {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Held {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

impl Connected for Held {
    type ConnectInfo = <Watched<Conn> as Connected>::ConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.io.connect_info()
    }
}

#[cfg(test)]
#[path = "reapi_conns_tests.rs"]
mod tests;

//! A gRPC client that speaks HTTP/2 itself (the `h2` crate) over a connection it reads as slowly
//! as a case needs, and not at all while it is held: what a client far away, or busy, is to a
//! frontend that writes it a large answer. The drain cases hold the client, stop the frontend,
//! and then read on: a frontend that exits with part of an answer unwritten breaks the answer
//! off, which the client sees.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Buf as _, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::fail::{Ctx as _, Fail, Outcome, check, check_eq};
use crate::wait::PROMPT;

/// The flow-control windows the client gives, stream and connection: larger than any answer a
/// case reads, so only the client's reading holds an answer back, never the window.
const WINDOW: u32 = 64 << 20;

/// The client's socket receive buffer: small, so the kernel holds little of an answer the client
/// has not read and the rest stays with the frontend, whose exit would lose it.
const RECEIVE_BUFFER: u32 = 64 << 10;

/// What the client reads at most at a time, fast and slow, and how long it waits after each read.
const FAST_SIP: usize = 256 << 10;
const SLOW_SIP: usize = 8 << 10;
const PAUSE: Duration = Duration::from_millis(10);

/// The gRPC paths the drain cases call.
pub const BATCH_READ: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchReadBlobs";
pub const BATCH_UPDATE: &str =
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/BatchUpdateBlobs";
pub const READ: &str = "/google.bytestream.ByteStream/Read";
pub const WRITE: &str = "/google.bytestream.ByteStream/Write";

/// A connection a client reads slowly, and not at all while `held` is set: [`FAST_SIP`] at a
/// time until `fast_for` bytes are read, then [`SLOW_SIP`], each read followed by [`PAUSE`].
struct Slow {
    tcp: TcpStream,
    held: Arc<AtomicBool>,
    fast_for: usize,
    read: usize,
    wait: Pin<Box<tokio::time::Sleep>>,
}

impl Slow {
    fn pause(&mut self) {
        let next = tokio::time::Instant::now() + PAUSE;
        self.wait.as_mut().reset(next);
    }
}

impl AsyncRead for Slow {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            ready!(self.wait.as_mut().poll(cx));
            if !self.held.load(Ordering::SeqCst) {
                break;
            }
            self.pause();
        }
        let sip = if self.read < self.fast_for {
            FAST_SIP
        } else {
            SLOW_SIP
        };
        let mut space = vec![0_u8; buf.remaining().min(sip)];
        let mut part = ReadBuf::new(&mut space);
        ready!(Pin::new(&mut self.tcp).poll_read(cx, &mut part))?;
        let got = part.filled();
        buf.put_slice(got);
        let len = got.len();
        if len > 0 {
            self.read += len;
            self.pause();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Slow {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// An HTTP/2 client of the REAPI listener at `reapi` over a [`Slow`] connection. `held` holds
/// its reading; it reads fast for `fast_for` bytes.
///
/// # Errors
/// The connection or its handshake failed.
pub async fn client(
    reapi: SocketAddr,
    held: &Arc<AtomicBool>,
    fast_for: usize,
) -> Outcome<h2::client::SendRequest<Bytes>> {
    let socket = tokio::net::TcpSocket::new_v4().ctx("a socket")?;
    socket
        .set_recv_buffer_size(RECEIVE_BUFFER)
        .ctx("a receive buffer size")?;
    let tcp = socket
        .connect(reapi)
        .await
        .ctx("connect to the REAPI listener")?;
    let io = Slow {
        tcp,
        held: Arc::clone(held),
        fast_for,
        read: 0,
        wait: Box::pin(tokio::time::sleep(Duration::ZERO)),
    };
    let (send, connection) = h2::client::Builder::new()
        .initial_window_size(WINDOW)
        .initial_connection_window_size(WINDOW)
        .handshake::<_, Bytes>(io)
        .await
        .ctx("an HTTP/2 connection")?;
    // Ends when the frontend closes the connection; what that says is read off the calls.
    tokio::spawn(connection);
    Ok(send)
}

/// `message` as one gRPC message: no compression, its length, its bytes.
#[must_use]
pub fn framed(message: &impl prost::Message) -> Bytes {
    let body = message.encode_to_vec();
    let mut frame = Vec::with_capacity(body.len() + 5);
    frame.push(0);
    frame.extend_from_slice(&u32::try_from(body.len()).unwrap_or(u32::MAX).to_be_bytes());
    frame.extend_from_slice(&body);
    Bytes::from(frame)
}

/// Opens the gRPC call `path` on `send` and sends `first`, the whole request when `last`.
/// Gives the head of the answer, still to come, and the request's stream.
///
/// # Errors
/// The connection takes no call.
pub async fn open(
    send: &h2::client::SendRequest<Bytes>,
    path: &str,
    first: &impl prost::Message,
    last: bool,
) -> Outcome<(h2::client::ResponseFuture, h2::SendStream<Bytes>)> {
    let mut ready = send
        .clone()
        .ready()
        .await
        .ctx("the connection takes a call")?;
    let request = http::Request::post(format!("http://127.0.0.1{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .ctx("a request")?;
    let (answer, mut sending) = ready.send_request(request, false).ctx("the call is sent")?;
    sending
        .send_data(framed(first), last)
        .ctx("the message is sent")?;
    Ok((answer, sending))
}

/// Makes the call `path` with `message` on `send` and waits for the head of the answer, which
/// must be one with a body to come.
///
/// # Errors
/// No head in time, or one that ends the call in headers alone.
pub async fn call(
    send: &h2::client::SendRequest<Bytes>,
    path: &str,
    message: &impl prost::Message,
) -> Outcome<h2::RecvStream> {
    let (answer, _sent) = open(send, path, message, true).await?;
    let head = head(answer, path).await?;
    check_eq(
        &head.status().as_u16(),
        &200,
        &format!("{path}: the HTTP status"),
    )?;
    check(
        head.headers().get("grpc-status").is_none(),
        format!("{path} was answered in headers alone: {:?}", head.headers()),
    )?;
    Ok(head.into_body())
}

/// The head of the answer to `what`, within the hang guard.
///
/// # Errors
/// No head in time, or the connection ended first.
pub async fn head(
    answer: h2::client::ResponseFuture,
    what: &str,
) -> Outcome<http::Response<h2::RecvStream>> {
    tokio::time::timeout(PROMPT, answer)
        .await
        .ctx(&format!("{what}: the head of the answer in time"))?
        .ctx(&format!(
            "{what}: the head of the answer (the connection ended)"
        ))
}

/// The `grpc-status` and `grpc-message` of an answer given in headers alone.
#[must_use]
pub fn status_of(head: &http::Response<h2::RecvStream>) -> (String, String) {
    let header = |name: &str| {
        head.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("none")
            .to_owned()
    };
    (header("grpc-status"), header("grpc-message"))
}

/// Reads the answer `body` to its end, and gives its messages, each without its prefix, and
/// the gRPC status its trailers give.
///
/// # Errors
/// The answer broke off (its connection closed with part of it unwritten), had no trailers,
/// or held a broken message.
pub async fn read_to_end(mut body: h2::RecvStream, what: &str) -> Outcome<(Vec<Bytes>, String)> {
    let mut data = BytesMut::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|e| {
            Fail::new(format!(
                "{what}: the answer broke off after {} bytes: {e}",
                data.len()
            ))
        })?;
        body.flow_control()
            .release_capacity(chunk.len())
            .ctx("capacity released")?;
        data.extend_from_slice(&chunk);
    }
    let trailers = body
        .trailers()
        .await
        .ctx(&format!("{what}: no trailers after {} bytes", data.len()))?
        .ctx(&format!("{what}: an answer with no trailers"))?;
    let status = trailers
        .get("grpc-status")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("none")
        .to_owned();
    Ok((messages(data.freeze(), what)?, status))
}

/// The gRPC messages of `data`, each without its prefix.
///
/// # Errors
/// A part of a prefix or of a message, or a compressed message.
pub fn messages(mut data: Bytes, what: &str) -> Outcome<Vec<Bytes>> {
    let mut messages = Vec::new();
    while !data.is_empty() {
        check(
            data.len() >= 5,
            format!("{what}: a part of a message prefix"),
        )?;
        check_eq(&data[0], &0, &format!("{what}: the compression flag"))?;
        let length = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
        let length = usize::try_from(length).ctx("a length")?;
        data.advance(5);
        check(data.len() >= length, format!("{what}: a part of a message"))?;
        messages.push(data.split_to(length));
    }
    Ok(messages)
}

#[cfg(test)]
#[path = "slow_tests.rs"]
mod tests;

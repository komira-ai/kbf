//! One plain HTTP/1.1 call on a connection of its own: what the driver asks the frontend's
//! operator API (`/readyz`, `/metrics`, the drain status) and an object store directly (the
//! length of an object, a bucket made), never through the frontend.

use std::net::SocketAddr;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;

use crate::fail::{Ctx as _, Outcome};

/// An answer: its status, its headers and its body.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: http::HeaderMap,
    pub body: Bytes,
}

impl Answer {
    /// The body as text.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The `Content-Length` the answer gives, if any.
    #[must_use]
    pub fn length(&self) -> Option<u64> {
        self.headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
    }
}

/// `method path` to `addr` with no body and the headers `headers`; `None` when the call failed
/// before an answer (nothing listens, the connection was closed unanswered).
pub async fn try_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Option<Answer> {
    let tcp = tokio::net::TcpStream::connect(addr).await.ok()?;
    let (mut send, connection) = http1::handshake(TokioIo::new(tcp)).await.ok()?;
    tokio::spawn(connection);
    let mut request = http::Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, addr.to_string());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Empty::<Bytes>::new()).ok()?;
    let answer = send.send_request(request).await.ok()?;
    let status = answer.status().as_u16();
    let headers = answer.headers().clone();
    let body = answer.into_body().collect().await.ok()?.to_bytes();
    Some(Answer {
        status,
        headers,
        body,
    })
}

/// [`try_call`], for a call that must be answered.
///
/// # Errors
/// `<method> <path> was not answered`.
pub async fn call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Outcome<Answer> {
    try_call(addr, method, path, headers)
        .await
        .ctx(&format!("{method} {path} on {addr} was not answered"))
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;

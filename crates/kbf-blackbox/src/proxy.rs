//! The fault proxy: an HTTP/1.1 proxy on loopback between the frontend and its object store,
//! which answers a request the way a busy, failing or switching store does when a rule says so,
//! and passes every other request on unchanged.
//!
//! The frontend is pointed at the proxy (`--pack-store-endpoint`), so every call it makes to the
//! store comes here first. A rule names the calls it takes (a method, a class of keys, ranged reads
//! or not) and what they get ([`Fault`]): an S3 error answer, a connection closed unanswered, a
//! read that gives no bytes, a write whose body is cut before its first byte as the store sees
//! it, or a wait at a gate the driver opens. A rule takes a number of calls or every call; the
//! first rule that matches a call takes it. Every call is logged ([`Seen`]) in the order it came,
//! so a case can tell what the frontend asked and in what order, and the gate counts the calls
//! parked at it, so a case can tell how many calls the frontend has in flight at once.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::handshake;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::fail::{Ctx as _, Outcome};

/// The body of an answer or of a request passed on.
type Body = UnsyncBoxBody<Bytes, BoxError>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The calls a rule takes, by key (the object key, after the bucket in the path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keys {
    /// Every key.
    Any,
    /// The large objects and the base tree's objects: `cas/l/<sha256>`.
    Large,
    /// [`Keys::Large`] but one key (the root of the base tree, which a case waits for apart).
    LargeBut(String),
    /// The packs: `cas/f/...`, but the start's self-test key (`.../selftest`).
    Packs,
    /// These keys alone (the packs written so far, which a case makes unreadable while the
    /// packs written later stay readable).
    Named(Vec<String>),
}

impl Keys {
    fn take(&self, key: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Large => key.starts_with("cas/l/"),
            Self::LargeBut(but) => key.starts_with("cas/l/") && key != but,
            Self::Packs => is_pack(key),
            Self::Named(keys) => keys.iter().any(|k| k == key),
        }
    }
}

/// Whether `key` is a pack's: `cas/f/...`, but the start's self-test key (`.../selftest`).
#[must_use]
pub fn is_pack(key: &str) -> bool {
    key.starts_with("cas/f/") && !key.ends_with("/selftest")
}

/// What a call a rule takes gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// An S3 error answer: the status and the error code of its XML body (`503`, `SlowDown`).
    Status(u16, &'static str),
    /// The connection is closed with no answer: a store that went away mid-call, a reset.
    Reset,
    /// The read of an object a store holds no bytes of (a store being switched, whose new
    /// instance does not have the object open yet): a ranged read answers `416 InvalidRange`
    /// with `Content-Range: bytes */0`, as S3 answers a range of an empty object, and a read of
    /// the whole object `200 OK` with no bytes.
    Empty,
    /// The request's head is sent on to the store, then the connection to the store is closed
    /// before the first byte of the body; the caller's connection is closed unanswered. What a
    /// store sees of a write whose body failed before it began.
    CutBody,
    /// The call waits at the gate until [`Proxy::release`], then is passed on.
    Park,
}

impl Fault {
    /// The fault's name in the log.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Status(_, code) => code,
            Self::Reset => "reset",
            Self::Empty => "empty",
            Self::CutBody => "cut-body",
            Self::Park => "parked",
        }
    }
}

/// A rule: the calls it takes and what they get, for `times` calls or (`None`) every call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub method: Option<&'static str>,
    pub keys: Keys,
    /// `Some(true)`: only reads of a range; `Some(false)`: only calls without one.
    pub ranged: Option<bool>,
    pub fault: Fault,
    pub times: Option<u32>,
}

impl Rule {
    /// Every `method` call (any method: `None`) to `keys` gets `fault`.
    #[must_use]
    pub fn on(method: Option<&'static str>, keys: Keys, fault: Fault) -> Self {
        Self {
            method,
            keys,
            ranged: None,
            fault,
            times: None,
        }
    }

    /// The rule for `times` calls only.
    #[must_use]
    pub fn times(mut self, times: u32) -> Self {
        self.times = Some(times);
        self
    }

    /// The rule for ranged reads only (`true`) or for calls without a range (`false`).
    #[must_use]
    pub fn ranged(mut self, ranged: bool) -> Self {
        self.ranged = Some(ranged);
        self
    }

    fn takes(&self, method: &str, key: &str, ranged: bool) -> bool {
        self.times != Some(0)
            && self.method.is_none_or(|m| m == method)
            && self.ranged.is_none_or(|r| r == ranged)
            && self.keys.take(key)
    }
}

/// A call the proxy took: its method, key, whether it asked for a range, and what it got
/// (`passed`, or the fault's name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub method: String,
    pub key: String,
    pub ranged: bool,
    pub got: &'static str,
}

#[derive(Debug, Default)]
struct State {
    rules: Vec<Rule>,
    seen: Vec<Seen>,
    parked: usize,
    most_parked: usize,
}

#[derive(Debug)]
struct Shared {
    upstream: SocketAddr,
    state: Mutex<State>,
    /// The gate: a parked call waits until the count passes the one it saw when it came.
    gate: tokio::sync::watch::Sender<u64>,
}

/// The fault proxy, serving on a loopback port until the runtime it was started on stops.
#[derive(Debug, Clone)]
pub struct Proxy {
    addr: SocketAddr,
    shared: Arc<Shared>,
}

/// The error that makes hyper close a caller's connection with no answer.
#[derive(Debug, thiserror::Error)]
#[error("the connection is closed unanswered")]
struct Cut;

impl Proxy {
    /// A proxy on a free loopback port in front of the store at `upstream`.
    ///
    /// # Errors
    /// No loopback port could be bound.
    pub async fn start(upstream: SocketAddr) -> Outcome<Self> {
        Self::bind("127.0.0.1:0", upstream).await
    }

    /// A proxy listening on `listen` in front of the store at `upstream`.
    ///
    /// # Errors
    /// `listen` could not be bound.
    pub async fn bind(listen: &str, upstream: SocketAddr) -> Outcome<Self> {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .ctx("bind the fault proxy")?;
        let addr = listener.local_addr().ctx("the fault proxy's address")?;
        let shared = Arc::new(Shared {
            upstream,
            state: Mutex::new(State::default()),
            gate: tokio::sync::watch::Sender::new(0),
        });
        let serving = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                // A listener that fails to accept serves no more.
                let (tcp, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => return,
                };
                let shared = Arc::clone(&serving);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        handle(Arc::clone(&shared), request)
                    });
                    // A connection closed unanswered ends here, as it should.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(tcp), service)
                        .await;
                });
            }
        });
        Ok(Self { addr, shared })
    }

    /// `http://127.0.0.1:<port>`, for `--pack-store-endpoint`.
    #[must_use]
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Adds `rule` after the rules there are.
    pub fn add(&self, rule: Rule) {
        self.lock().rules.push(rule);
    }

    /// Removes every rule: every call is passed on from now on (a parked call stays parked until
    /// [`Proxy::release`]).
    pub fn clear(&self) {
        self.lock().rules.clear();
    }

    /// The rules that were given a number of calls and have some left.
    #[must_use]
    pub fn unspent(&self) -> Vec<Rule> {
        self.lock()
            .rules
            .iter()
            .filter(|r| r.times.is_some_and(|n| n > 0))
            .cloned()
            .collect()
    }

    /// Every call so far, in the order they came.
    #[must_use]
    pub fn seen(&self) -> Vec<Seen> {
        self.lock().seen.clone()
    }

    /// The calls parked at the gate since it last opened.
    #[must_use]
    pub fn parked(&self) -> usize {
        self.lock().parked
    }

    /// The most calls parked at the gate at once so far.
    #[must_use]
    pub fn most_parked(&self) -> usize {
        self.lock().most_parked
    }

    /// Opens the gate for the calls parked at it now, and gives how many they are; a call that
    /// comes later is parked, and counted from none.
    pub fn release(&self) -> usize {
        let mut state = self.lock();
        let released = state.parked;
        state.parked = 0;
        self.shared.gate.send_modify(|n| *n += 1);
        released
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.lock()
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the call gets: the fault of the first rule that takes it, spending one of its calls.
    fn decide(&self, method: &str, key: &str, ranged: bool) -> Option<Fault> {
        let mut state = self.lock();
        let fault = state
            .rules
            .iter_mut()
            .find(|r| r.takes(method, key, ranged))
            .map(|rule| {
                rule.times = rule.times.map(|n| n - 1);
                rule.fault
            });
        state.seen.push(Seen {
            method: method.to_owned(),
            key: key.to_owned(),
            ranged,
            got: fault.map_or("passed", Fault::name),
        });
        fault
    }

    /// Waits at the gate until it opens for this call. The call is counted while the state is
    /// locked, and the gate is read under the same lock, so a release either counts the call and
    /// opens for it, or comes before it and leaves it parked for the next.
    async fn park(&self) {
        let mut gate = self.gate.subscribe();
        let came = {
            let mut state = self.lock();
            state.parked += 1;
            state.most_parked = state.most_parked.max(state.parked);
            *gate.borrow_and_update()
        };
        // The sender lives as long as the proxy, so this ends only when the gate opens.
        let _ = gate.wait_for(|opened| *opened > came).await;
    }
}

/// The object key of a path `/<bucket>/<key>`.
fn key_of(path: &str) -> &str {
    path.trim_start_matches('/')
        .split_once('/')
        .map_or("", |(_, key)| key)
}

async fn handle(
    shared: Arc<Shared>,
    request: http::Request<Incoming>,
) -> Result<http::Response<Body>, Cut> {
    let method = request.method().as_str().to_owned();
    let key = key_of(request.uri().path()).to_owned();
    let ranged = request.headers().contains_key(http::header::RANGE);
    match shared.decide(&method, &key, ranged) {
        None => forward(shared.upstream, request).await,
        Some(Fault::Status(status, code)) => Ok(error(status, code)),
        Some(Fault::Reset) => Err(Cut),
        Some(Fault::Empty) => Ok(empty(ranged)),
        Some(Fault::CutBody) => {
            let (head, _) = request.into_parts();
            cut_after_head(shared.upstream, &head).await;
            Err(Cut)
        }
        Some(Fault::Park) => {
            shared.park().await;
            forward(shared.upstream, request).await
        }
    }
}

/// An answer of `status` with `body`.
fn answer(status: u16, body: Body) -> http::Response<Body> {
    let mut answer = http::Response::new(body);
    *answer.status_mut() = http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::OK);
    answer
}

/// What a store that holds no bytes of an object answers a read of it, `ranged` or whole.
fn empty(ranged: bool) -> http::Response<Body> {
    if !ranged {
        return answer(200, body(Empty::<Bytes>::new()));
    }
    let mut reply = error(416, "InvalidRange");
    reply.headers_mut().insert(
        http::header::CONTENT_RANGE,
        http::HeaderValue::from_static("bytes */0"),
    );
    reply
}

/// An S3 error answer.
fn error(status: u16, code: &str) -> http::Response<Body> {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <Error><Code>{code}</Code><Message>the fault proxy answered {code}</Message></Error>"
    );
    let mut reply = answer(status, body(Full::new(Bytes::from(xml))));
    reply.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/xml"),
    );
    reply
}

/// A body that cannot fail, as the proxy's own answers are.
fn body(
    whole: impl hyper::body::Body<Data = Bytes, Error = std::convert::Infallible> + Send + 'static,
) -> Body {
    whole
        .map_err(|never| -> BoxError { match never {} })
        .boxed_unsync()
}

/// Passes `request` on to the store at `upstream` over a connection of its own, and its answer
/// back; a store that cannot be reached, or that ends the call unanswered, closes the caller's
/// connection unanswered too.
async fn forward(
    upstream: SocketAddr,
    request: http::Request<Incoming>,
) -> Result<http::Response<Body>, Cut> {
    let tcp = tokio::net::TcpStream::connect(upstream)
        .await
        .map_err(|_| Cut)?;
    let (mut send, connection) = handshake(TokioIo::new(tcp)).await.map_err(cut)?;
    tokio::spawn(connection);
    let request = request.map(|body| body.map_err(|e| Box::new(e) as BoxError).boxed_unsync());
    let answer = send.send_request(request).await.map_err(|_| Cut)?;
    Ok(answer.map(|body| body.map_err(|e| Box::new(e) as BoxError).boxed_unsync()))
}

/// Sends the request `head` to the store at `upstream` as it came, its `Content-Length` and all,
/// then closes the connection before any byte of the body, and reads what the store answers to
/// the end, so the store has handled the cut request when this returns.
async fn cut_after_head(upstream: SocketAddr, head: &http::request::Parts) {
    let Ok(mut tcp) = tokio::net::TcpStream::connect(upstream).await else {
        return;
    };
    let target = head
        .uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let mut text = format!("{} {target} HTTP/1.1\r\n", head.method);
    for (name, value) in &head.headers {
        text.push_str(&format!(
            "{name}: {}\r\n",
            String::from_utf8_lossy(value.as_bytes())
        ));
    }
    text.push_str("\r\n");
    // A write or shutdown that fails leaves a connection the read below finds closed.
    let _ = tcp.write_all(text.as_bytes()).await;
    let _ = tcp.shutdown().await;
    let mut said = Vec::new();
    let _ = tokio::time::timeout(crate::wait::PROMPT, tcp.read_to_end(&mut said)).await;
}

/// Any failure of a call passed on: the caller's connection is closed unanswered.
fn cut<E>(_: E) -> Cut {
    Cut
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;

//! The storage node's certificate, key and client CA replaced on disk while it runs: the
//! flags (`--tls-reload-interval-secs`, `--storage-tls-*`) through
//! `StorageFlags::listener`, the real listener, and tonic clients that do real TLS
//! handshakes. The reload engine's own cases are in `kbf-tls`; these show that the storage
//! node serves each handshake from the source its flags make, which takes the flags'
//! interval, and that the role check still reads the caller's certificate.
//!
//! No test here depends on the clock. The node's look at its files is taken by hand
//! ([`TlsSource::reload`] on the source its listener serves from, what its poller calls),
//! and each look's outcome is asserted; the node's own poller is set to its longest
//! interval, an hour, so it takes no look while a test runs. That an `Incoming` starts
//! the poller and the poller looks every interval is kbf-tls's own case, in its
//! tests/reload.rs, not shown here. No test holds a deadline: a wait that never ends is ended by
//! nextest's slow-timeout for this binary (`.config/nextest.toml`). A client attempt dials
//! once ([`dial_once`]), so one that is refused is one connection that ended, and its call
//! ends with the connection, not a channel that dials again for as long as the node
//! refuses it.

#[path = "support/attempt.rs"]
mod attempt;

use std::future::pending;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use attempt::{Closing, dial_once};

use kbf_front::{Cache, CacheStorage, SegmentsConfig};
use kbf_server::storage_node::{command, parse};
use kbf_server::{BoundStorage, bind_storage};
use kbf_storage::Storage as _;
use kbf_storage::service::{ROLE_URI_PREFIX, RemoteStorage};
use kbf_tls::{Outcome, TlsSource};
use kbf_types::{Digest, DigestFunction};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

/// The node's reload interval in these tests: the longest the flag takes, so the node's
/// poller takes no look while a test runs and every look is the test's own.
const NO_LOOK_WHILE_TESTING: &str = "3600";

struct Ca(CertifiedIssuer<'static, KeyPair>);

struct Pair {
    cert: String,
    key: String,
}

fn ca(name: &str) -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.distinguished_name.push(DnType::CommonName, name);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    Ca(CertifiedIssuer::self_signed(params, KeyPair::generate().expect("key")).expect("CA"))
}

impl Ca {
    fn pem(&self) -> String {
        self.0.pem()
    }

    /// A server certificate for `localhost`.
    fn server(&self) -> Pair {
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        self.sign(params)
    }

    /// A client certificate that names `role`.
    fn client(&self, role: &str) -> Pair {
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("params");
        params.subject_alt_names = vec![SanType::URI(
            format!("{ROLE_URI_PREFIX}{role}").try_into().expect("IA5"),
        )];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        self.sign(params)
    }

    fn sign(&self, params: CertificateParams) -> Pair {
        let key = KeyPair::generate().expect("key");
        let cert = params.signed_by(&key, &self.0).expect("sign");
        Pair {
            cert: cert.pem(),
            key: key.serialize_pem(),
        }
    }
}

/// A directory of its own, removed when it drops.
fn dir(name: &str) -> kbf_testkit::dir::TestDir {
    kbf_testkit::dir::TestDir::under(
        env!("CARGO_TARGET_TMPDIR"),
        &format!("storage-tls-reload-{name}"),
    )
}

/// Replaces `dir/file` whole, as a renewal tool does.
fn put(dir: &Path, file: &str, contents: &str) {
    let aside = dir.join(format!("{file}.new"));
    std::fs::write(&aside, contents).expect("write");
    std::fs::rename(&aside, dir.join(file)).expect("rename");
}

fn flag(dir: &Path, name: &str, file: &str) -> String {
    format!("--{name}={}", dir.join(file).display())
}

/// The flags of `kbf storage` for a node whose TLS files are in `dir`.
fn argv(dir: &Path, interval: &str) -> Vec<String> {
    vec![
        "storage".to_owned(),
        "--storage-listen=127.0.0.1:0".to_owned(),
        format!("--tls-reload-interval-secs={interval}"),
        flag(dir, "storage-tls-cert", "server.pem"),
        flag(dir, "storage-tls-key", "server.key"),
        flag(dir, "storage-client-ca", "ca.pem"),
    ]
}

/// A client of the node at `addr` that trusts only `trust`'s certificates and presents
/// `identity`, over one connection ([`dial_once`]); `None` if the connection or the
/// handshake fails.
async fn attempt(addr: SocketAddr, trust: &Ca, identity: &Pair) -> Option<RemoteStorage> {
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(trust.pem()))
        .domain_name("localhost")
        .identity(Identity::from_pem(&identity.cert, &identity.key));
    let endpoint = Endpoint::from_shared(format!("https://{addr}"))
        .expect("endpoint")
        .tls_config(tls)
        .expect("TLS");
    let channel = dial_once(endpoint).await?;
    Some(RemoteStorage::new(channel, 0))
}

/// A running storage node over the listener its flags make.
struct Node {
    addr: SocketAddr,
    tls: TlsSource,
}

impl Node {
    fn start(dir: &Path, server: &Pair, client_ca: &Ca) -> Self {
        put(dir, "server.pem", &server.cert);
        put(dir, "server.key", &server.key);
        put(dir, "ca.pem", &client_ca.pem());
        let flags = parse(
            &command()
                .try_get_matches_from(argv(dir, NO_LOOK_WHILE_TESTING))
                .expect("flags"),
        )
        .expect("taken");
        let listener = flags.listener().expect("listener");
        let tls = listener.tls.clone().expect("the node has TLS");
        let storage: Arc<dyn kbf_storage::Storage> = Arc::new(CacheStorage::new(
            Arc::new(Cache::memory()),
            SegmentsConfig::DEFAULT,
        ));
        let BoundStorage { addr, serving } =
            bind_storage(storage, listener, pending()).expect("bind");
        tokio::spawn(async move { serving.await.expect("serve") });
        Self { addr, tls }
    }

    /// A client that trusts only `trust`'s certificates and presents `identity`.
    async fn client(&self, trust: &Ca, identity: &Pair) -> Option<RemoteStorage> {
        attempt(self.addr, trust, identity).await
    }

    /// Whether a new client is answered: the server's certificate verified by `trust`,
    /// and `identity` admitted to ask `FindMissing`.
    async fn answers(&self, trust: &Ca, identity: &Pair) -> bool {
        match self.client(trust, identity).await {
            Some(client) => answered(&client).await,
            None => false,
        }
    }

    /// Has the node look at its files now, as its poller does every interval, and says
    /// how the look ended. The next handshake uses what the look applied.
    fn look(&self) -> Outcome {
        self.tls.reload()
    }
}

/// Whether `client`'s `FindMissing` is answered. On a connection the node refused, the
/// call ends with the connection: the client dials once, so it fails, not dials again.
async fn answered(client: &RemoteStorage) -> bool {
    let digests = [Digest::new(DigestFunction::Sha256, [4; 32], 1)];
    client.find_missing(&digests).await.is_ok()
}

/// A certificate renewed by replacing the files: a connection open at the time keeps
/// being answered, a client that trusts only the new issuer is answered once the files
/// are looked at again, the old issuer's client is not, and the role check still reads
/// the caller's certificate through the reloading acceptor (a certificate naming no
/// role of the node is refused, as before).
///
/// Kills: a storage listener that reads its certificate once (the new issuer's client
/// is never answered); a renewal that ends the open connections (the held client fails);
/// an admission that reads only tonic's own TLS state, which the reloading acceptor does
/// not fill (every call is refused, so the first assertion fails).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewed_storage_certificate_is_served_without_a_restart() {
    let (old_issuer, new_issuer, clients) = (ca("old issuer"), ca("new issuer"), ca("clients"));
    let d = dir("renewal");
    let node = Node::start(&d, &old_issuer.server(), &clients);
    let frontend = clients.client("frontend");

    let held = node.client(&old_issuer, &frontend).await.expect("connects");
    assert!(answered(&held).await, "a frontend is admitted");
    assert!(
        !node.answers(&old_issuer, &clients.client("admin")).await,
        "a role the node does not know is refused"
    );
    assert!(!node.answers(&new_issuer, &frontend).await);

    let renewed = new_issuer.server();
    put(&d, "server.pem", &renewed.cert);
    put(&d, "server.key", &renewed.key);
    assert_eq!(node.look(), Outcome::Applied, "the renewed pair");

    assert!(node.answers(&new_issuer, &frontend).await, "new handshake");
    assert!(!node.answers(&old_issuer, &frontend).await);
    assert!(answered(&held).await, "the open connection survives");
    assert_eq!(node.tls.reloads().rejected, 0);
}

/// Bad states on disk during a renewal keep the working pair serving and are counted:
/// the new certificate beside the old key (a pair caught between its two writes), a
/// certificate file that is not PEM (counted once, however often it is looked at), and
/// the new certificate beside the old key again; then the complete pair is applied.
///
/// Kills: a listener that takes a mismatched pair (the old issuer's client would stop
/// being answered, or the handshakes would fail); a swap before validation (the same);
/// a bad state that is not counted (`rejected`), or is counted again at a second look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_caught_mid_renewal_or_garbage_keeps_the_working_certificate() {
    let (old_issuer, new_issuer, clients) = (ca("old issuer"), ca("new issuer"), ca("clients"));
    let d = dir("bad-states");
    let node = Node::start(&d, &old_issuer.server(), &clients);
    let frontend = clients.client("frontend");
    let renewed = new_issuer.server();
    let held = node.client(&old_issuer, &frontend).await.expect("connects");

    // The certificate is written first, the key not yet.
    put(&d, "server.pem", &renewed.cert);
    assert_eq!(node.look(), Outcome::Rejected, "the half-written pair");
    put(&d, "server.pem", "this is not a certificate\n");
    assert_eq!(node.look(), Outcome::Rejected, "the garbage");
    assert_eq!(
        node.look(),
        Outcome::Unchanged,
        "the garbage looked at again"
    );
    put(&d, "server.pem", &renewed.cert);
    assert_eq!(
        node.look(),
        Outcome::Rejected,
        "the half-written pair again"
    );

    assert!(node.answers(&old_issuer, &frontend).await, "still the old");
    assert!(!node.answers(&new_issuer, &frontend).await);
    assert!(answered(&held).await);
    assert_eq!(node.tls.reloads().applied, 0);

    // The key arrives: the pair is whole and is picked up.
    put(&d, "server.key", &renewed.key);
    assert_eq!(node.look(), Outcome::Applied, "the complete pair");
    assert!(node.answers(&new_issuer, &frontend).await);
    assert!(!node.answers(&old_issuer, &frontend).await);
    assert!(answered(&held).await);
    assert_eq!(node.tls.reloads().rejected, 3);
}

/// The client CA bundle is reloaded too: a client certificate from a CA that is added
/// to the file is admitted to new connections, one from the CA that is taken out is
/// refused to new connections, and a connection already open under the old bundle keeps
/// being answered (a connection keeps the roots it handshook under).
///
/// Kills: a trust bundle read once at start; a reload that swaps the certificate but
/// keeps the first verifier; a reload that ends connections open under the old bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_client_ca_bundle_is_reloaded() {
    let (issuer, first, second) = (ca("issuer"), ca("first clients"), ca("second clients"));
    let d = dir("client-ca");
    let node = Node::start(&d, &issuer.server(), &first);
    let (from_first, from_second) = (first.client("frontend"), second.client("frontend"));

    let held = node.client(&issuer, &from_first).await.expect("connects");
    assert!(answered(&held).await);
    assert!(!node.answers(&issuer, &from_second).await);

    put(&d, "ca.pem", &second.pem());
    assert_eq!(node.look(), Outcome::Applied, "the new bundle");

    assert!(node.answers(&issuer, &from_second).await, "new trust root");
    assert!(!node.answers(&issuer, &from_first).await, "old trust root");
    assert!(answered(&held).await, "the open connection survives");

    // A bundle with nothing usable in it is refused, and the second CA keeps serving.
    put(&d, "ca.pem", "");
    assert_eq!(node.look(), Outcome::Rejected, "the empty bundle");
    assert!(node.answers(&issuer, &from_second).await);
    assert!(!node.answers(&issuer, &from_first).await);
    assert_eq!(
        node.tls.reloads(),
        kbf_tls::Reloads {
            applied: 1,
            rejected: 1,
            unchanged: 0,
        }
    );
}

/// A client attempt of this file is one connection, even when its connection closes
/// before its call goes out, which is how the node refuses a client certificate under
/// TLS 1.3: a server that completes each handshake and then ends the session
/// ([`Closing`]) counts one connection per attempt, and each attempt's call ends,
/// unanswered.
///
/// Kills: a client helper over `Endpoint::connect()`, whose channel dials again for as
/// long as each new connection closes the same way (a refused attempt that never ends,
/// and the test with it).
#[tokio::test]
async fn a_refused_attempt_is_one_connection_and_its_call_ends() {
    const ATTEMPTS: usize = 3;
    let (issuer, clients) = (ca("issuer"), ca("clients"));
    let server = issuer.server();
    let closing = Closing::start(&server.cert, &server.key);
    let frontend = clients.client("frontend");

    for n in 1..=ATTEMPTS {
        let client = attempt(closing.addr, &issuer, &frontend).await;
        closing.let_go(n).await;
        if let Some(client) = client {
            assert!(!answered(&client).await, "a closed session answered");
        }
    }
    assert_eq!(
        closing.accepted(),
        ATTEMPTS,
        "an attempt dialed more than once"
    );
}

/// The flags: the files must make a configuration at start (a certificate that is not
/// PEM refuses the node with the TLS error, not a node that serves nothing), the
/// interval is bounded as the other listeners' is and is the one the node's TLS source
/// takes, and a plain-text loopback node has no TLS source to look at.
///
/// Kills: a start that defers a bad file to the first look; an unbounded interval (zero
/// would spin the poller); an interval flag the source never sees; a TLS source on a plain
/// listener.
#[tokio::test]
async fn the_node_needs_good_files_at_start_and_a_bounded_interval() {
    let (issuer, clients) = (ca("issuer"), ca("clients"));
    let d = dir("flags");
    put(&d, "server.pem", "not a certificate");
    put(&d, "server.key", &issuer.server().key);
    put(&d, "ca.pem", &clients.pem());
    let flags = parse(
        &command()
            .try_get_matches_from(argv(&d, "5"))
            .expect("flags"),
    )
    .expect("taken");
    let refused = flags.listener().expect_err("a bad certificate file");
    assert!(refused.to_string().starts_with("TLS: "), "{refused}");

    // Good files: the interval of the flag is the one of the source the listener serves from.
    let good = issuer.server();
    put(&d, "server.pem", &good.cert);
    put(&d, "server.key", &good.key);
    let flags = parse(
        &command()
            .try_get_matches_from(argv(&d, "5"))
            .expect("flags"),
    )
    .expect("taken");
    let tls = flags.listener().expect("good files").tls.expect("TLS");
    let shown = format!("{tls:?}");
    assert!(shown.contains("interval: 5s"), "{shown}");

    for bad in ["0", "3601", "soon"] {
        assert!(
            command().try_get_matches_from(argv(&d, bad)).is_err(),
            "{bad}"
        );
    }

    let plain = parse(
        &command()
            .try_get_matches_from(["storage", "--storage-listen=127.0.0.1:0"])
            .expect("flags"),
    )
    .expect("taken");
    assert!(plain.listener().expect("loopback").tls.is_none());
}

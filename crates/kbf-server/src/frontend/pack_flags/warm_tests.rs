//! The sidecar warm flags: what they need, what they make, what opening them checks, and that the
//! warm they open asks a node's S3 front for the first byte of the sidecar, signed with its own
//! key.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::error::ErrorKind;
use kbf_objstore::s3::fake::FakeS3;
use kbf_objstore::{Capabilities, ObjectKey, ObjectStore as _};
use kbf_pack_index::PackIndex;
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_state::ManualClock;

use super::WarmFlags;
use crate::frontend::{self, FrontendFlags};
use crate::test_dir::scratch_dir;

/// What a frontend needs of the command line apart from the pack store.
const BASE: [&str; 5] = [
    "frontend",
    "--storage=http://127.0.0.1:1",
    "--listen=127.0.0.1:0",
    "--worker-listen=127.0.0.1:0",
    "--api-listen=127.0.0.1:0",
];

/// The flags of a pack store, which the warm needs.
const STORE: [&str; 5] = [
    "--state-store=postgres:///kbf?host=/run/postgresql",
    "--pack-index",
    "--pack-store-endpoint=http://127.0.0.1:9",
    "--pack-store-bucket=kbf-packs",
    "--pack-store-credentials-file=/etc/kbf/pack.json",
];

/// The key pair of the packs' store.
const PACK_KEYS: &str = r#"{"access_key_id": "AKIDEXAMPLE", "secret_access_key": "hunter2"}"#;

/// The key pair the nodes take.
const NODE_KEYS: &str = r#"{"access_key_id": "warm-key", "secret_access_key": "warm-secret"}"#;

/// The flags of a frontend given `more` after the base.
fn parsed(more: &[&str]) -> Result<FrontendFlags, clap::Error> {
    let argv = BASE.iter().chain(more).copied();
    frontend::parse(&frontend::command().try_get_matches_from(argv)?)
}

/// The file called `name` in `dir` of this text, readable by its owner alone.
fn file(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).expect("written");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("mode set");
    path
}

fn index() -> Arc<dyn PackIndex> {
    Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())))
}

/// Asserts that no node is asked unless `--sidecar-warm-endpoint` is given, that it needs the
/// pack store and its credentials file and the file needs it, and that the flags make the
/// endpoints in the order given and the file.
#[test]
fn the_warm_flags_need_the_pack_store_and_their_key_and_make_the_setting() {
    let plain = parsed(&STORE).expect("parses").packs.expect("packs");
    assert_eq!(plain.warm, None);

    let endpoint = "--sidecar-warm-endpoint=http://127.0.0.1:7";
    let key = "--sidecar-warm-credentials-file=/etc/kbf/warm.json";
    let missing = ErrorKind::MissingRequiredArgument;
    let kind = |more: &[&str]| parsed(more).expect_err("refused").kind();
    assert_eq!(kind(&[endpoint, key]), missing, "no pack store");
    let mut no_key = STORE.to_vec();
    no_key.push(endpoint);
    assert_eq!(kind(&no_key), missing, "no credentials file");
    let mut key_only = STORE.to_vec();
    key_only.push(key);
    assert_eq!(kind(&key_only), missing, "a file and no endpoint");

    let mut both = STORE.to_vec();
    both.extend(["--sidecar-warm-endpoint=http://127.0.0.1:8", endpoint, key]);
    let flags = parsed(&both).expect("parses").packs.expect("packs");
    assert_eq!(
        flags.warm,
        Some(WarmFlags {
            endpoints: vec![
                "http://127.0.0.1:8".to_owned(),
                "http://127.0.0.1:7".to_owned()
            ],
            credentials_file: PathBuf::from("/etc/kbf/warm.json"),
        })
    );
}

/// The pack flags of a store in `dir`, with the warm of `endpoints`.
fn flags_with_warm(dir: &Path, endpoints: &[&str]) -> super::PackFlags {
    let mut argv = BASE.to_vec();
    argv.extend(&STORE[..2]);
    let pack_key = file(dir, "pack.json", PACK_KEYS);
    let warm_key = file(dir, "warm.json", NODE_KEYS);
    let pack_key = format!("--pack-store-credentials-file={}", pack_key.display());
    let warm_key = format!("--sidecar-warm-credentials-file={}", warm_key.display());
    argv.extend([
        "--pack-store-endpoint=http://127.0.0.1:9",
        "--pack-store-bucket=kbf-packs",
        pack_key.as_str(),
        warm_key.as_str(),
    ]);
    let endpoints: Vec<String> = endpoints
        .iter()
        .map(|endpoint| format!("--sidecar-warm-endpoint={endpoint}"))
        .collect();
    argv.extend(endpoints.iter().map(String::as_str));
    let matches = frontend::command()
        .try_get_matches_from(argv)
        .expect("parses");
    frontend::parse(&matches)
        .expect("parses")
        .packs
        .expect("packs")
}

/// Asserts that the flags open into packs whose metrics count each node of the warm (nothing is
/// sent to open them), and that each thing the warm flags name that cannot be used is refused
/// naming its flag: an endpoint the store client does not take, an endpoint given twice, and a
/// credentials file that is not there.
#[test]
fn the_warm_opens_into_the_packs_or_is_refused_by_flag() {
    let dir = scratch_dir("warm-open");
    let ok = flags_with_warm(dir.path(), &["http://127.0.0.1:7", "http://127.0.0.1:8"]);
    let packs = ok.open(index()).expect("opens");
    let mut text = String::new();
    packs.render_metrics(&mut text);
    for endpoint in ["http://127.0.0.1:7", "http://127.0.0.1:8"] {
        let line = format!(
            "kbf_l2_sidecar_warms_total{{endpoint=\"{endpoint}\",result=\"answered\"}} 0\n"
        );
        assert!(text.contains(&line), "{text}");
    }

    let tls = flags_with_warm(dir.path(), &["https://127.0.0.1:7"]);
    let said = tls.open(index()).expect_err("refused").to_string();
    assert!(said.starts_with("--sidecar-warm-endpoint: "), "{said}");

    let twice = flags_with_warm(dir.path(), &["http://127.0.0.1:7", "http://127.0.0.1:7"]);
    let said = twice.open(index()).expect_err("refused").to_string();
    assert_eq!(
        said,
        "--sidecar-warm-endpoint: endpoint \"http://127.0.0.1:7\": given twice"
    );

    let mut gone = flags_with_warm(dir.path(), &["http://127.0.0.1:7"]);
    let file = dir.path().join("none.json");
    gone.warm.as_mut().expect("a warm").credentials_file = file.clone();
    let said = gone.open(index()).expect_err("refused").to_string();
    let head = format!("--sidecar-warm-credentials-file {}: ", file.display());
    assert!(said.starts_with(&head), "{said}");
}

/// Asserts what the warm sends a node: a GET of the first byte of the sidecar's key in the
/// packs' bucket, signed with the nodes' own key (the node refuses any other), and that the
/// node's answer is counted `answered`. A node that refuses the key is counted `failed`.
#[tokio::test]
async fn the_warm_asks_a_node_for_the_first_byte_signed_with_its_own_key() {
    let dir = scratch_dir("warm-ask");
    let node = FakeS3::start().await;
    let refusing = FakeS3::start().await;
    let key = ObjectKey::new(format!("cas/l2/{}", "ab".repeat(32))).expect("a key");
    for service in [&node, &refusing] {
        let store = service.store(Capabilities {
            conditional_put: true,
            object_lock: false,
        });
        store
            .put_new(&key, bytes::Bytes::from_static(b"L2 sidecar"), None)
            .await
            .expect("held");
    }
    node.require_credentials("warm-key", "warm-secret");
    refusing.require_credentials("another-key", "another-secret");
    let flags = WarmFlags {
        endpoints: vec![node.endpoint().to_owned(), refusing.endpoint().to_owned()],
        credentials_file: file(dir.path(), "warm.json", NODE_KEYS),
    };
    let warm = flags.warm("tierstore-fake", "us-east-1").expect("a warm");

    warm.ask(&key);

    let line = |endpoint: &str, result: &str| {
        format!("kbf_l2_sidecar_warms_total{{endpoint=\"{endpoint}\",result=\"{result}\"}} 1\n")
    };
    let (answered, failed) = (
        line(node.endpoint(), "answered"),
        line(refusing.endpoint(), "failed"),
    );
    let mut text = String::new();
    // The asks are on tasks of their own: let them run until both have ended.
    for _ in 0..100_000 {
        text.clear();
        warm.render(&mut text);
        if text.contains(&answered) && text.contains(&failed) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(text.contains(&answered), "{text}");
    assert!(text.contains(&failed), "{text}");
    let path = format!("GET /tierstore-fake/{key}?");
    let gets: Vec<String> = node
        .requests()
        .into_iter()
        .filter(|request| request.starts_with("GET "))
        .collect();
    assert_eq!(gets, vec![path], "one GET of the sidecar");
}

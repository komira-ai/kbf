//! The start's publish of the kbf base tree, over an in-memory pack store: what it writes, the
//! `job-tree/` row it records and how each failure is named. The helper [`bundle_dir`] writes a
//! release's bundles for the tests that serve a frontend (`executor_tests`).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kbf_front::action_tree::BaseTree;
use kbf_front::start_retry::StartRetry;
use kbf_front::{PackSettings, Packs};
use kbf_objstore::{Capabilities, KeyPrefix, MemoryStore, ObjectKey, ObjectStore as _, PageSize};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::PackIndex as _;
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_state::fake::{Fake, Flaw};
use kbf_state::{ManualClock, Store};
use kbf_tree_bundle::{Dir, Facts, Node, Writer, file_name};
use sha2::{Digest as _, Sha256};

use super::Start;
use crate::frontend::start_wait::tests::{Busy, on_clock, service};
use crate::job_tree;
use crate::job_tree::tests::Refusing;
use crate::serve::ServeError;
use crate::test_dir::scratch_dir;
use crate::test_log::capture;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

pub(in crate::frontend) fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// What a bundle holds: its root's digest and each object's, in hex, in the bundle's order.
pub(in crate::frontend) struct Bundled {
    pub(in crate::frontend) root: String,
    pub(in crate::frontend) objects: Vec<String>,
}

/// The bundle of `commit` for `platform`, a tree of `/etc/passwd`, `/usr/bin/tool` and
/// `/.kbf-tools/kbf-task`: its bytes and what is in it.
pub(in crate::frontend) fn bundle(commit: &str, platform: &str) -> (Vec<u8>, Bundled) {
    bundle_with(commit, platform, b"kbf-task")
}

/// [`bundle`], its task tool the bytes `task`.
fn bundle_with(commit: &str, platform: &str, task: &[u8]) -> (Vec<u8>, Bundled) {
    let files: [&[u8]; 3] = [b"root:x:0:0::/root:/bin/nologin\n", b"tool\n", task];
    let mut etc = Dir::new();
    etc.insert("passwd", Node::file(files[0], false));
    let mut bin = Dir::new();
    bin.insert("tool", Node::file(files[1], true));
    let mut usr = Dir::new();
    usr.insert("bin", Node::Dir(bin));
    let mut tools = Dir::new();
    tools.insert("kbf-task", Node::file(files[2], true));
    let mut root = Dir::new();
    root.insert("etc", Node::Dir(etc));
    root.insert("usr", Node::Dir(usr));
    root.insert(".kbf-tools", Node::Dir(tools));
    let built = root.build().expect("a tree");
    let facts = Facts {
        commit: commit.to_owned(),
        platform: platform.to_owned(),
        root: built.root.clone(),
        entries: built.entries,
        depth: built.depth as u64,
        normalised: Vec::new(),
    };
    let mut writer = Writer::new(Vec::new(), &facts).expect("a bundle");
    let mut objects = Vec::new();
    for file in files {
        objects.push(writer.object(file).expect("written"));
    }
    for (_, manifest) in &built.manifests {
        objects.push(writer.object(manifest).expect("written"));
    }
    let bundled = Bundled {
        root: built.root,
        objects,
    };
    (writer.finish().expect("finished"), bundled)
}

/// Writes into `dir` the bundles of the release `commit` for each of `platforms`, and the
/// release's `SHA256SUMS` that lists them: what a frontend's `--executor-base-tree` names. Gives
/// what the tree holds (the same for every platform).
pub(in crate::frontend) fn bundle_dir(dir: &Path, commit: &str, platforms: &[&str]) -> Bundled {
    let mut sums = String::new();
    for platform in platforms {
        let (bytes, _) = bundle(commit, platform);
        let name = file_name(commit, platform);
        std::fs::write(dir.join(&name), &bytes).expect("a bundle");
        sums.push_str(&format!("{}  {name}\n", sha(&bytes)));
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).expect("the sums");
    bundle(commit, "linux-x86_64").1
}

fn packs() -> (Packs, Arc<MemoryStore>) {
    let (packs, objects, _) = packs_indexed();
    (packs, objects)
}

/// [`packs`], and their pack index.
fn packs_indexed() -> (Packs, Arc<MemoryStore>, Arc<MemoryPackIndex>) {
    let objects = Arc::new(MemoryStore::new(Capabilities {
        conditional_put: true,
        object_lock: false,
    }));
    let index = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
    let keys = PackKeys::new(WriterKind::Frontend, "fe1", "boot1").expect("keys");
    let packs = Packs::new(
        Arc::clone(&objects),
        index.clone(),
        keys,
        PackSettings::default(),
    );
    (packs.expect("packs"), objects, index)
}

/// How many objects the pack store holds.
async fn held(objects: &MemoryStore) -> usize {
    let prefix = KeyPrefix::new("").expect("a prefix");
    let page = objects.list(&prefix, None, PageSize::MAX).await;
    page.expect("a listing").objects.len()
}

fn state() -> Arc<Fake> {
    Arc::new(Fake::with_flaw(
        Arc::new(ManualClock::default()),
        Flaw::None,
    ))
}

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(1_700_000_000_456)
}

fn start(dir: &Path, packs: Packs, state: Option<Arc<dyn Store>>) -> Start {
    Start {
        cache: super::super::base_fetch::Cache {
            dir: dir.to_owned(),
            url: String::new(),
            keep: 1,
            timeout: Duration::from_secs(5),
            instance: "test".to_owned(),
            held: Arc::default(),
        },
        platform: "linux-x86_64".to_owned(),
        packs,
        state,
        slot: Arc::new(std::sync::OnceLock::new()),
        arm64: None,
        list: false,
        republish: Arc::default(),
        retry: retry(),
    }
}

/// The retry of a frontend's start: the stores of these tests answer nothing it retries.
fn retry() -> StartRetry {
    StartRetry::new(Duration::from_secs(120))
}

fn key_of(hex: &str) -> ObjectKey {
    ObjectKey::new(format!("cas/l/{hex}")).expect("a key")
}

/// Asserts that the start writes the tree's objects to the pack store, records
/// `job-tree/<root>` with the commit and the clock's time, and says so in one line with the
/// root and the counts; and that a second start over the same row writes no object and leaves the
/// row as the first left it. Catches: a publish that forgets the row, a row rewritten by a later
/// start, and a start that logs nothing an operator can read.
#[tokio::test]
async fn the_start_publishes_the_tree_and_records_it_once() {
    let dir = scratch_dir("base-tree-publish");
    let root = bundle_dir(&dir, COMMIT, &["linux-x86_64"]).root;
    let (packs, objects) = packs();
    let store = state();
    let lines = capture();

    let first = start(&dir, packs.clone(), Some(store.clone()))
        .publish_as(COMMIT, now)
        .await
        .expect("published");

    assert_eq!(first.root.hash_hex(), root);
    assert_eq!(first.held, 0);
    assert!(first.written > 0);
    assert!(
        objects
            .len(&key_of(&root))
            .await
            .expect("a length")
            .is_some()
    );
    let row = store
        .get(&job_tree::key(&root))
        .expect("read")
        .expect("a row");
    assert_eq!(
        row.value,
        format!(r#"{{"release":"{COMMIT}","first_published_ms":1700000000456}}"#).into_bytes()
    );
    let text = lines.text();
    assert!(text.contains("published the kbf base tree"), "{text}");
    assert!(text.contains(&root), "{text}");
    assert!(
        text.contains(&format!("written={}", first.written)),
        "{text}"
    );
    assert!(text.contains("held=0"), "{text}");

    let later = start(&dir, packs, Some(store.clone()))
        .publish_as(COMMIT, || now() + Duration::from_secs(60))
        .await
        .expect("again");

    assert_eq!((later.written, later.held), (0, first.written));
    assert_eq!(store.get(&job_tree::key(&root)).expect("read"), Some(row));
    let text = lines.text();
    assert!(text.contains("recorded by an earlier publish"), "{text}");
}

/// Asserts that a frontend without a state store publishes the tree and writes no row (there is
/// nowhere to write it). Catches: a start that needs `--state-store` to publish.
#[tokio::test]
async fn without_a_state_store_the_tree_is_published_and_no_row_is_written() {
    let dir = scratch_dir("base-tree-no-state");
    let root = bundle_dir(&dir, COMMIT, &["linux-x86_64"]).root;
    let (packs, objects) = packs();

    let published = start(&dir, packs, None)
        .publish_as(COMMIT, now)
        .await
        .expect("published");

    assert_eq!(published.root.hash_hex(), root);
    assert!(
        objects
            .len(&key_of(&root))
            .await
            .expect("a length")
            .is_some()
    );
}

/// Asserts that a failing publish (no bundle for the platform) is a start error that names
/// `--executor-base-tree` and the bundle's path, and records no row. Catches: a start that goes
/// on without a base tree, and one that records a tree it did not publish.
#[tokio::test]
async fn a_publish_that_fails_names_the_flag_and_records_nothing() {
    let dir = scratch_dir("base-tree-missing");
    bundle_dir(&dir, COMMIT, &["linux-arm64"]);
    let (packs, _) = packs();
    let store = state();

    let error = start(&dir, packs, Some(store.clone()))
        .publish_as(COMMIT, now)
        .await
        .expect_err("refused");

    let ServeError::BaseTree(why) = &error else {
        panic!("not a base tree error: {error}");
    };
    assert!(
        error.to_string().starts_with("--executor-base-tree: "),
        "{error}"
    );
    assert!(why.contains(&file_name(COMMIT, "linux-x86_64")), "{why}");
    assert!(
        store
            .scan_prefix(job_tree::PREFIX)
            .expect("a scan")
            .is_empty()
    );
}

/// Asserts that a build that does not know its commit (`BUILD_COMMIT_FULL` empty) fails the
/// start naming the flag and why. Catches: a start that looks for `kbf-base-tree--linux-...`.
#[tokio::test]
async fn a_build_without_a_commit_fails_the_start() {
    let dir = scratch_dir("base-tree-no-commit");
    bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let (packs, objects) = packs();

    let error = start(&dir, packs, None)
        .publish_as("", now)
        .await
        .expect_err("refused");

    assert_eq!(
        error.to_string(),
        "--executor-base-tree: this build does not know its commit, so it has no base tree"
    );
    assert_eq!(held(&objects).await, 0);
}

/// Asserts that a state store that fails the record fails the start naming the flag and the
/// row's key, after the objects were published. Catches: a record that is lost without a word.
#[tokio::test]
async fn a_state_store_that_fails_the_record_fails_the_start() {
    let dir = scratch_dir("base-tree-record-fails");
    let root = bundle_dir(&dir, COMMIT, &["linux-x86_64"]).root;
    let (packs, _) = packs();
    let refusing: Arc<dyn Store> = Arc::new(Refusing(Fake::with_flaw(
        Arc::new(ManualClock::default()),
        Flaw::None,
    )));

    let error = start(&dir, packs, Some(refusing))
        .publish_as(COMMIT, now)
        .await
        .expect_err("refused");

    assert_eq!(
        error.to_string(),
        format!(
            "--executor-base-tree: {}: state store failure: the disk is full",
            job_tree::key(&root)
        )
    );
}

/// Asserts that a publish sets the base it published in the executor's slot, and that a
/// failed publish leaves the slot empty: the executor writes no action tree over a base that
/// was not published.
#[tokio::test]
async fn the_published_base_is_set_for_the_executor_and_a_failed_one_is_not() {
    let dir = scratch_dir("base-tree-slot");
    bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let (packs, _) = packs();
    let ready = start(&dir, packs.clone(), None);
    let slot = Arc::clone(&ready.slot);
    let published = ready.publish_as(COMMIT, now).await.expect("published");
    assert_eq!(slot.get(), Some(&published.base));

    let failed = start(&dir, packs, None);
    let empty = Arc::clone(&failed.slot);
    assert!(failed.publish_as("another-commit", now).await.is_err());
    assert!(empty.get().is_none());
}

/// Asserts that a publish sets, for the executor, a publish again of the same bundle into the
/// same store: once the store lost the tree's root, it writes the root back and nothing else (each
/// object held costs a length check), answers that one object was absent, and says so in a line; with the bundle gone from the cache it
/// fails naming why; and a failed first publish sets none.
#[tokio::test]
async fn a_publish_sets_a_publish_again_that_writes_back_what_the_store_lost() {
    let dir = scratch_dir("base-tree-again");
    let root = bundle_dir(&dir, COMMIT, &["linux-x86_64"]).root;
    let (packs, objects) = packs();
    let ready = start(&dir, packs.clone(), None);
    let again = Arc::clone(&ready.republish);
    let published = ready.publish_as(COMMIT, now).await.expect("published");
    objects.delete(&key_of(&root)).await.expect("lost");
    let lines = capture();

    let republish = again.get().expect("set for the executor");
    let absent = republish.run().await.expect("published again");

    assert!(
        objects
            .len(&key_of(&root))
            .await
            .expect("a length")
            .is_some()
    );
    assert_eq!(absent, 1, "the root alone was absent");
    let text = lines.text();
    assert!(text.contains("published the kbf base tree again"), "{text}");
    assert!(text.contains("written=1"), "{text}");
    let held = published.written - 1;
    assert!(text.contains(&format!("held={held}")), "{text}");
    std::fs::remove_file(dir.join(file_name(COMMIT, "linux-x86_64"))).expect("removed");
    assert!(republish.run().await.is_err());

    let failed = start(&dir, packs, None);
    let none = Arc::clone(&failed.republish);
    assert!(failed.publish_as("another-commit", now).await.is_err());
    assert!(none.get().is_none());
}

/// Asserts that a start whose cache directory is empty fetches the release it is, publishes the
/// tree of the fetched bundle exactly as one staged by hand, and logs that the bundle is ready;
/// and that a start over a cache of another release's files (a release that is not the one this
/// binary is) fetches this release beside it. Catches: a start that still demands the
/// operator's copy of the release.
#[tokio::test]
async fn an_empty_cache_is_filled_from_the_release_and_the_tree_published() {
    let dir = scratch_dir("base-tree-fetch");
    let fake = crate::frontend::base_fetch::tests::Fake::start().await;
    fake.release(COMMIT);
    let (first_packs, objects) = packs();
    let lines = capture();
    let mut ready = start(&dir, first_packs, None);
    ready.cache.url = fake.url("/releases");
    let root = bundle(COMMIT, "linux-x86_64").1.root;

    let published = ready.publish_as(COMMIT, now).await.expect("published");

    assert_eq!(published.root.hash_hex(), root);
    assert!(published.written > 0);
    assert!(
        objects
            .len(&key_of(&root))
            .await
            .expect("a length")
            .is_some()
    );
    assert!(dir.path().join(COMMIT).join("SHA256SUMS").is_file());
    let text = lines.text();
    assert!(text.contains("the kbf base tree bundle is ready"), "{text}");
    assert!(text.contains("fetched the kbf base tree bundle"), "{text}");

    let beside = scratch_dir("base-tree-fetch-beside");
    let other = "9".repeat(40);
    bundle_dir(&beside, &other, &["linux-x86_64"]);
    let (more, _) = packs();
    let mut ready = start(&beside, more, None);
    ready.cache.url = fake.url("/releases");
    ready.publish_as(COMMIT, now).await.expect("this release");
    assert!(beside.path().join(COMMIT).is_dir());
    assert!(
        beside.path().join("SHA256SUMS").is_file(),
        "the loose files stay"
    );
}

/// Asserts that a start whose release cannot be fetched fails naming `--executor-base-tree` and
/// the page, with the slot empty. Catches: a start that goes on without a base tree.
#[tokio::test]
async fn a_release_that_cannot_be_fetched_fails_the_start_naming_the_flag() {
    let dir = scratch_dir("base-tree-fetch-refused");
    let fake = crate::frontend::base_fetch::tests::Fake::start().await;
    fake.list(&[]);
    let (packs, _) = packs();
    let mut ready = start(&dir, packs, None);
    ready.cache.url = fake.url("/releases");
    let slot = Arc::clone(&ready.slot);

    let error = ready.publish_as(COMMIT, now).await.expect_err("refused");

    let text = error.to_string();
    assert!(text.starts_with("--executor-base-tree: "), "{text}");
    assert!(text.contains("no release lists both"), "{text}");
    assert!(slot.get().is_none());
}

/// Asserts that a start's base-tree cache names its downloads with the executor's instance id,
/// the one id of the process (two configs draw two ids: `each_config_gets_an_instance_id_of_its_own`).
/// Catches: two frontends of one host that download one commit into one directory.
#[test]
fn a_start_downloads_under_the_executors_instance_id() {
    let mut config = crate::executor::Config::new("front-1");
    config.instance = "fe-a".to_owned();

    let start = Start::new(&js_flags(config), packs().0, None, retry());

    assert_eq!(start.cache.instance, "fe-a");
}

/// Asserts that a start lists the base tree exactly when the executor writes tree lists: with
/// `--executor-input-tree provider`, the default, or with Macs (`--executor-mac-task-bundle`),
/// whose jobs' trees are always tree lists; and not with `manifests` named and no Macs.
/// Catches: a frontend of the manifests' path that keeps and flattens every manifest of the
/// base for nothing; a frontend on the default whose base is never listed, so every run is
/// unavailable; and a frontend with Macs on manifests, which refuses every Mac action before a
/// job is made ("the kbf base tree is not listed: no tree list can be written").
#[test]
fn a_start_lists_the_base_only_for_tree_lists() {
    let provider = crate::executor::Config::new("front-1");
    let mut manifests = provider.clone();
    manifests.input_tree = crate::executor::InputTree::Manifests;
    let mut macs = manifests.clone();
    macs.mac = Some(crate::executor::MacPool {
        bundle: format!("registry.test/kbf-task@sha256:{}", "cd".repeat(32)),
        os_version: 26,
        roots: None,
    });

    assert!(!Start::new(&js_flags(manifests), packs().0, None, retry()).list);
    assert!(Start::new(&js_flags(provider), packs().0, None, retry()).list);
    assert!(Start::new(&js_flags(macs), packs().0, None, retry()).list);
}

/// Asserts that a start told to list publishes a listed base into the slot, and one not told
/// to publishes the base unlisted. Catches: the flag not reaching the publish.
#[tokio::test]
async fn a_start_told_to_list_publishes_a_listed_base() {
    for list in [false, true] {
        let dir = scratch_dir(if list {
            "base-tree-listed"
        } else {
            "base-tree-unlisted"
        });
        bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
        let mut ready = start(&dir, packs().0, None);
        ready.list = list;
        let slot = Arc::clone(&ready.slot);

        let published = ready.publish_as(COMMIT, now).await.expect("published");

        assert_eq!(published.base.is_listed(), list);
        assert_eq!(slot.get().map(BaseTree::is_listed), Some(list));
    }
}

/// Asserts that a start whose pack store answers 503 `SlowDown` to three writes of the base
/// tree publishes it: each write is made again after waits of 0.5, 1 and 2 s, every object is
/// written and the tree recorded. Catches: the start that ended at one `SlowDown` of a store
/// that was restarting, and so rolled the frontend's update back.
#[tokio::test]
async fn a_start_answered_slow_down_three_times_publishes_the_tree() {
    let dir = scratch_dir("base-tree-slow-down");
    let bundled = bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let slow_down = || service(503, "SlowDown", "busy");
    let objects = Busy::new([slow_down(), slow_down(), slow_down()], None);
    let store = state();
    let (retry, clock) = on_clock(120);
    let mut ready = start(&dir, objects.packs(), Some(store.clone()));
    ready.retry = retry;

    let published = ready.publish_as(COMMIT, now).await.expect("published");

    assert_eq!(published.written, bundled.objects.len() as u64);
    assert_eq!(clock.waits(), [0.5, 1.0, 2.0].map(Duration::from_secs_f64));
    assert_eq!(objects.writes(), bundled.objects.len() + 3);
    let row = store.get(&format!("{}{}", job_tree::PREFIX, bundled.root));
    assert!(row.expect("a read").is_some());
}

/// Asserts that a start whose pack store answers 503 `SlowDown` for ever fails when the bound
/// of 30 s has passed, with exit 1 and a line that names the flag, the key, the store's last
/// answer, the attempts and the 30 s; nothing is recorded. Catches: a start held for ever by a
/// store that stays down, and a give-up that does not say how long it tried.
#[tokio::test]
async fn a_start_answered_slow_down_for_ever_fails_at_the_bound() {
    let dir = scratch_dir("base-tree-slow-down-for-ever");
    let bundled = bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let objects = Busy::new([], Some(service(503, "SlowDown", "busy")));
    let store = state();
    let (retry, clock) = on_clock(30);
    let mut ready = start(&dir, objects.packs(), Some(store.clone()));
    ready.retry = retry;

    let error = ready.publish_as(COMMIT, now).await.expect_err("given up");

    assert!(matches!(error, ServeError::StartWait { .. }), "{error}");
    let first = &bundled.objects[0];
    assert_eq!(
        error.to_string(),
        format!(
            "--executor-base-tree: cas/l/{first}: the store failed the write: store answered 503 \
             SlowDown: busy (still failing after 7 attempts over 30.0 s); gave up at \
             --pack-store-start-wait-secs=30"
        )
    );
    let waits = [0.5, 1.0, 2.0, 4.0, 8.0, 8.0, 6.5].map(Duration::from_secs_f64);
    assert_eq!(clock.waits(), waits);
    assert!(
        store
            .scan_prefix(job_tree::PREFIX)
            .expect("a scan")
            .is_empty()
    );
}

/// Asserts that a start whose pack store answers a write of the base tree 403 fails at once, as
/// before the retry: no wait, one write, the line naming the flag, the key and the answer.
/// Catches: a refusal retried for the whole bound, which holds a start that cannot succeed.
#[tokio::test]
async fn a_start_answered_403_fails_at_once() {
    let dir = scratch_dir("base-tree-denied");
    let bundled = bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let objects = Busy::new([service(403, "AccessDenied", "no")], None);
    let (retry, clock) = on_clock(120);
    let mut ready = start(&dir, objects.packs(), None);
    ready.retry = retry;

    let error = ready.publish_as(COMMIT, now).await.expect_err("refused");

    let first = &bundled.objects[0];
    assert!(matches!(error, ServeError::BaseTree(_)), "{error}");
    assert_eq!(
        error.to_string(),
        format!(
            "--executor-base-tree: cas/l/{first}: the store failed the write: store answered 403 \
             AccessDenied: no"
        )
    );
    assert!(clock.waits().is_empty(), "{:?}", clock.waits());
    assert_eq!(objects.writes(), 1);
}

fn js_flags(config: crate::executor::Config) -> super::super::JsAgentFlags {
    let image = format!("docker://registry.test/app@sha256:{}", "ab".repeat(32));
    let image = kbf_types::ImageRef::parse(&image).expect("an image");
    super::super::JsAgentFlags {
        config,
        max_run: None,
        job_url: String::new(),
        token_file: "/nowhere/token".into(),
        class_token_files: Default::default(),
        ca_file: None,
        base_image: image.clone(),
        kbf_image: image,
        base_tree: "/nowhere/base-tree".into(),
        base_tree_url: String::new(),
        base_tree_keep: 1,
        base_tree_timeout: Duration::from_secs(5),
        published: Arc::default(),
        arm64: None,
        republish: Arc::default(),
        put_retry: Duration::from_secs(5),
        manifest_writes: kbf_front::action_tree::MANIFEST_WRITES,
    }
}

/// Asserts that a start that lists its base tree records, in the packs' pack index, the cells of
/// every object of the bundle under its key `cas/l/<sha256>`, in the task it hands back (the start
/// does not wait for it), and that a start that does not list records none. Catches: a start
/// that publishes the base tree and leaves its objects with no cells, which leaves every tree
/// list over the base with no L2 sidecar at its write.
#[tokio::test]
async fn a_listed_start_records_the_cells_of_every_object_of_the_base() {
    let dir = scratch_dir("base-tree-cells");
    let bundled = bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let keys: Vec<String> = bundled
        .objects
        .iter()
        .map(|hex| format!("cas/l/{hex}"))
        .collect();
    let (packs, _, index) = packs_indexed();
    let mut ready = start(&dir, packs, None);
    ready.list = true;

    let (published, recording) = ready
        .publish_recording(COMMIT, now)
        .await
        .expect("published");
    recording.await.expect("the task ended");

    assert!(published.cells.is_empty(), "taken for the record");
    let cells = index.object_cells(&keys).expect("cells");
    assert!(cells.iter().all(Option::is_some), "{cells:?}");

    let (packs, _, index) = packs_indexed();
    let unlisted = start(&dir, packs, None).publish_recording(COMMIT, now);
    let (_, recording) = unlisted.await.expect("published unlisted");
    recording.await.expect("the task ended");

    let cells = index.object_cells(&keys).expect("cells");
    assert!(cells.iter().all(Option::is_none), "{cells:?}");
}

/// The exit code a host with no copy of the base tree cached gives a job over the tree `bundled`
/// in `objects`: 135 (SIGBUS, the task tool cannot be loaded) while the store lacks any object
/// of it, else 0.
async fn host_without_a_cache(objects: &MemoryStore, bundled: &Bundled) -> i32 {
    for object in bundled.objects.iter().chain([&bundled.root]) {
        if objects
            .len(&key_of(object))
            .await
            .expect("a length")
            .is_none()
        {
            return 135;
        }
    }
    0
}

/// Asserts the recovery with no restart: the store drops objects of the published base tree
/// after the start (the file under `/etc` and the root, which no later release wrote), so a
/// host with no copy cached ends the job with 135 before the task tool can report; the executor
/// has the base tree checked before the next attempt, which writes back exactly what the store
/// lost and counts it, and the next job, the tree whole again, answers the callers with its
/// result.
#[tokio::test(start_paused = true)]
async fn a_base_tree_the_store_lost_after_the_start_is_written_again_and_the_next_run_succeeds() {
    let dir = scratch_dir("base-tree-lost-after-start");
    let bundled = bundle_dir(&dir, COMMIT, &["linux-x86_64"]);
    let (packs, objects) = packs();
    let ready = start(&dir, packs, None);
    let again = Arc::clone(&ready.republish);
    ready.publish_as(COMMIT, now).await.expect("published");
    let rig = crate::executor::tests::Rig::start().await;
    let republish = again.get().expect("set for the executor").clone();
    let _ = rig.ingest.republish.set(republish);
    let lost = [bundled.objects[0].clone(), bundled.root.clone()];
    for object in &lost {
        objects.delete(&key_of(object)).await.expect("lost");
    }
    let before = held(&objects).await;

    let caller = rig.submit(1);
    let first = rig.submitted(&caller, 0).await;
    let first_ended = host_without_a_cache(&objects, &bundled).await;
    rig.host_finishes(&first, first_ended);
    let second = rig.submitted(&caller, 1).await;
    let second_ended = host_without_a_cache(&objects, &bundled).await;
    rig.host_finishes(&second, second_ended);
    let done = rig.until_done(&caller).await;

    assert_eq!((first_ended, second_ended), (135, 0));
    assert!(matches!(done, kbf_front::Finished::Ran(_)), "{done:?}");
    assert_eq!(
        held(&objects).await,
        before + lost.len(),
        "the lost ones alone"
    );
    assert_eq!(rig.counted("kbf_executor_base_tree_absent_total "), 2);
}

/// Writes into `dir` the release's `linux-x86_64` bundle and a `SHA256SUMS` that lists it, and,
/// when `arm64` says so, the same into the arm64 cache `dir/arm64/` for its `linux-arm64` bundle
/// (whose task tool is another, so its tree is another). Gives what each tree holds, x86_64's
/// first.
fn both_bundles(dir: &Path, arm64: bool) -> (Bundled, Bundled) {
    let (x86_64, x86_64_tree) = bundle(COMMIT, "linux-x86_64");
    let (arm, arm_tree) = bundle_with(COMMIT, "linux-arm64", b"kbf-task arm64");
    let arm64_dir = dir.join(super::ARM64_CACHE);
    std::fs::create_dir_all(&arm64_dir).expect("the arm64 cache");
    let written = std::iter::once((dir.to_owned(), "linux-x86_64", x86_64))
        .chain(arm64.then_some((arm64_dir, "linux-arm64", arm)));
    for (dir, platform, bytes) in written {
        let name = file_name(COMMIT, platform);
        std::fs::write(dir.join(&name), &bytes).expect("a bundle");
        let sums = format!("{}  {name}\n", sha(&bytes));
        std::fs::write(dir.join("SHA256SUMS"), sums).expect("the sums");
    }
    (x86_64_tree, arm_tree)
}

/// A start over the cache `dir` serving arm64 too, its arm64 bundle read from `dir/arm64/`, and
/// the slot its arm64 tree is set in.
fn start_arm64(
    dir: &Path,
    packs: Packs,
    state: Option<Arc<dyn Store>>,
) -> (Start, Arc<std::sync::OnceLock<BaseTree>>) {
    let mut ready = start(dir, packs, state);
    let cache = super::super::base_fetch::Cache {
        dir: dir.join(super::ARM64_CACHE),
        held: Arc::default(),
        ..ready.cache.clone()
    };
    let slot: Arc<std::sync::OnceLock<BaseTree>> = Arc::default();
    ready.arm64 = Some((cache, Arc::clone(&slot)));
    (ready, slot)
}

/// Asserts that a start that serves arm64 too (`--executor-arm64-base-image`) publishes the
/// release's bundle of `--executor-arch` and its `linux-arm64` one, from its own cache
/// (`<DIR>/arm64/`): each tree set in its own slot, each root's objects written and recorded as
/// its own `job-tree/` row, and a line for each naming its platform; that the tree it answers is
/// the x86_64 one; that the publish again it sets writes back what the store lost of either
/// tree; and that it fails, naming the arm64 bundle, once that bundle is gone from its cache.
/// Catches an arm64 frontend whose arm64 slot is never set (every arm64 run unavailable), set to
/// the x86_64 tree, or whose arm64 objects the store loses for good.
#[tokio::test]
async fn a_start_that_serves_arm64_publishes_and_records_both_trees_and_publishes_both_again() {
    let dir = scratch_dir("base-tree-arm64");
    let (x86_64, arm64) = both_bundles(&dir, true);
    assert_ne!(x86_64.root, arm64.root);
    let (packs, objects) = packs();
    let store = state();
    let lines = capture();
    let (ready, arm64_slot) = start_arm64(&dir, packs, Some(store.clone()));
    let (slot, again) = (Arc::clone(&ready.slot), Arc::clone(&ready.republish));

    let published = ready.publish_as(COMMIT, now).await.expect("published");

    assert_eq!(published.root.hash_hex(), x86_64.root);
    assert_eq!(slot.get(), Some(&published.base));
    assert!(
        arm64_slot.get().is_some(),
        "the arm64 tree is set for the executor"
    );
    assert_ne!(arm64_slot.get(), slot.get());
    for root in [&x86_64.root, &arm64.root] {
        assert!(
            objects
                .len(&key_of(root))
                .await
                .expect("a length")
                .is_some()
        );
        assert!(
            store.get(&job_tree::key(root)).expect("read").is_some(),
            "{root}"
        );
    }
    let text = lines.text();
    assert!(text.contains("linux-x86_64"), "{text}");
    assert!(text.contains("linux-arm64"), "{text}");

    objects.delete(&key_of(&x86_64.root)).await.expect("lost");
    objects.delete(&key_of(&arm64.root)).await.expect("lost");
    let republish = again.get().expect("set");
    let absent = republish.run().await.expect("published again");
    assert_eq!(absent, 2, "each root was absent");
    for root in [&x86_64.root, &arm64.root] {
        assert!(
            objects
                .len(&key_of(root))
                .await
                .expect("a length")
                .is_some()
        );
    }

    let arm64_dir = dir.join(super::ARM64_CACHE);
    std::fs::remove_file(arm64_dir.join(file_name(COMMIT, "linux-arm64"))).expect("removed");
    let why = republish.run().await.expect_err("the arm64 bundle is gone");
    assert!(why.contains("linux-arm64"), "{why}");
}

/// Asserts that a start that serves arm64 over a cache with no `linux-arm64` bundle fails the
/// start naming the flag and the arm64 cache, and sets no arm64 tree, as a missing bundle of
/// `--executor-arch` does.
/// Catches a frontend that starts serving arm64 with no arm64 base tree to write its trees over.
#[tokio::test]
async fn a_start_that_serves_arm64_without_its_bundle_fails_naming_the_flag() {
    let dir = scratch_dir("base-tree-arm64-missing");
    both_bundles(&dir, false);
    let (ready, arm64_slot) = start_arm64(&dir, packs().0, None);

    let error = ready.publish_as(COMMIT, now).await.expect_err("refused");

    let ServeError::BaseTree(why) = &error else {
        panic!("{error:?}");
    };
    assert!(why.contains(super::ARM64_CACHE), "{why}");
    assert!(
        error.to_string().starts_with("--executor-base-tree: "),
        "{error}"
    );
    assert!(arm64_slot.get().is_none());
}

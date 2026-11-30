//! The warm of a written L2 sidecar: each build node is asked for the sidecar's first byte once
//! it is stored, a sidecar not written now is asked of no node, and a node that fails or is full
//! neither fails the write nor holds the other nodes.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use kbf_objstore::{
    ByteRange, Capabilities, KeyPrefix, ListPage, ListToken, ObjectKey, ObjectStore,
    ObjectStoreError, PageSize,
};
use tokio::sync::Semaphore;

use super::sidecar::{Emitted, SidecarError};
use super::sidecar_tests::{harness, locked, record_all, sidecar_of, three_objects};
use super::warm::{SidecarWarm, WARMS_IN_FLIGHT};

/// How a test node answers a read.
#[derive(Clone)]
enum Answer {
    /// With the byte asked for.
    Byte,
    /// With a failure of the store.
    Fail,
    /// Once the gate gives it a permit, then with the byte.
    Held(Arc<Semaphore>),
}

/// The S3 front of a test node: records every read it is asked, as `(key, offset, len)`.
#[derive(Clone)]
struct Node {
    asked: Arc<Mutex<Vec<(String, u64, u64)>>>,
    answer: Answer,
}

impl Node {
    fn new(answer: Answer) -> Self {
        Self {
            asked: Arc::default(),
            answer,
        }
    }

    fn asked(&self) -> Vec<(String, u64, u64)> {
        locked(&self.asked).clone()
    }
}

impl ObjectStore for Node {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            conditional_put: false,
            object_lock: false,
        }
    }

    async fn put_new(
        &self,
        _key: &ObjectKey,
        _body: Bytes,
        _retain_until: Option<SystemTime>,
    ) -> Result<(), ObjectStoreError> {
        Err(ObjectStoreError::Unsupported("a warm writes nothing"))
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        range: ByteRange,
    ) -> Result<Bytes, ObjectStoreError> {
        locked(&self.asked).push((key.to_string(), range.offset(), range.size()));
        match &self.answer {
            Answer::Byte => Ok(Bytes::from_static(b"L")),
            Answer::Fail => Err(ObjectStoreError::Unsupported("a node that fails")),
            Answer::Held(gate) => {
                let permit = gate.acquire().await;
                drop(permit);
                Ok(Bytes::from_static(b"L"))
            }
        }
    }

    async fn delete(&self, _key: &ObjectKey) -> Result<(), ObjectStoreError> {
        Err(ObjectStoreError::Unsupported("a warm deletes nothing"))
    }

    async fn list(
        &self,
        _prefix: &KeyPrefix,
        _after: Option<&ListToken>,
        _max_keys: PageSize,
    ) -> Result<ListPage, ObjectStoreError> {
        Err(ObjectStoreError::Unsupported("a warm lists nothing"))
    }
}

/// A warm of `nodes`, each counted under `http://node-<i>:9300`.
fn warm_of(nodes: &[Node]) -> Arc<SidecarWarm> {
    Arc::new(SidecarWarm::new(
        nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (format!("http://node-{i}:9300"), node.clone()))
            .collect(),
    ))
}

/// What the warm renders.
fn rendered(warm: &SidecarWarm) -> String {
    let mut out = String::new();
    warm.render(&mut out);
    out
}

/// The rendered lines of node `i`: answered, failed and dropped.
fn counts(i: usize, answered: u64, failed: u64, dropped: u64) -> String {
    let name = "kbf_l2_sidecar_warms_total";
    let endpoint = format!("http://node-{i}:9300");
    format!(
        "{name}{{endpoint=\"{endpoint}\",result=\"answered\"}} {answered}\n\
         {name}{{endpoint=\"{endpoint}\",result=\"failed\"}} {failed}\n\
         {name}{{endpoint=\"{endpoint}\",result=\"dropped\"}} {dropped}\n"
    )
}

/// The whole rendering of a warm whose nodes counted `each`, in order.
fn family(each: &[(u64, u64, u64)]) -> String {
    let mut out = String::from(
        "# HELP kbf_l2_sidecar_warms_total Asks of the first byte of a written L2 sidecar, of \
         the S3 front of each build node's tierstore, so that its cache fills the sidecar: by \
         node endpoint, and by how the ask ended: answered, failed, or dropped (the node's asks \
         were all in flight).\n# TYPE kbf_l2_sidecar_warms_total counter\n",
    );
    for (i, (answered, failed, dropped)) in each.iter().enumerate() {
        out.push_str(&counts(i, *answered, *failed, *dropped));
    }
    out
}

/// Lets the warm's tasks run, then until it renders `want`: the asks of a test node end without
/// a wait of their own, so a few turns of the current-thread scheduler end them all. The first
/// hundred turns are always taken, so that an ask spawned when none should be has run (and been
/// recorded) before a test asserts that none was. Fails if the asks do not end as `want` says.
async fn settle(warm: &SidecarWarm, want: &str) {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    for _ in 0..1000 {
        if rendered(warm) == want {
            return;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(rendered(warm), want, "the asks did not end as expected");
}

/// Catches a sidecar that no node is asked for, or that a node is asked for more than its
/// first byte: a sidecar dual emission writes is asked of every node, once each, for the one
/// byte at offset 0 of `cas/l2/<id>`, and counted answered.
#[tokio::test]
async fn a_written_sidecar_is_asked_of_every_node_for_its_first_byte_once() {
    let h = harness();
    let (v2, objects) = three_objects(&h);
    record_all(&h, &objects);
    let nodes = [Node::new(Answer::Byte), Node::new(Answer::Byte)];
    let warm = warm_of(&nodes);
    let sidecars = h.sidecars.clone().with_warm(Arc::clone(&warm));

    assert_eq!(sidecars.emit(&v2).await.expect("emitted"), Emitted::Written);

    settle(&warm, &family(&[(1, 0, 0), (1, 0, 0)])).await;
    for node in &nodes {
        assert_eq!(node.asked(), vec![(sidecar_of(&v2), 0, 1)]);
    }
}

/// Catches a warm of a sidecar the frontend did not write now: a sidecar already in the store
/// is kept and asked of no node, and a list left unlisted (an object it names has no recorded
/// cells) has no sidecar to ask for.
#[tokio::test]
async fn a_sidecar_already_stored_or_not_written_is_asked_of_no_node() {
    let h = harness();
    let (v2, objects) = three_objects(&h);
    let node = Node::new(Answer::Byte);
    let warm = warm_of(std::slice::from_ref(&node));
    let sidecars = h.sidecars.clone().with_warm(Arc::clone(&warm));

    let unlisted = sidecars.emit(&v2).await.expect("emitted");
    assert!(matches!(unlisted, Emitted::Unlisted { .. }), "{unlisted:?}");
    record_all(&h, &objects);
    h.sidecars
        .emit(&v2)
        .await
        .expect("written without the warm");
    assert_eq!(sidecars.emit(&v2).await.expect("emitted"), Emitted::Written);

    settle(&warm, &family(&[(0, 0, 0)])).await;
    assert!(node.asked().is_empty(), "{:?}", node.asked());
}

/// Catches a warm that runs before the sidecar is stored, or for a write that failed: a
/// sidecar whose write the store fails is asked of no node.
#[tokio::test]
async fn a_sidecar_whose_write_failed_is_asked_of_no_node() {
    let h = harness();
    let (v2, objects) = three_objects(&h);
    record_all(&h, &objects);
    let node = Node::new(Answer::Byte);
    let warm = warm_of(std::slice::from_ref(&node));
    let sidecars = h.sidecars.clone().with_warm(Arc::clone(&warm));
    *locked(&h.objects.failing) = Some(ObjectStoreError::Unsupported("a store that fails"));

    let failed = sidecars.emit(&v2).await;

    assert!(matches!(failed, Err(SidecarError::Store(_))), "{failed:?}");
    settle(&warm, &family(&[(0, 0, 0)])).await;
    assert!(node.asked().is_empty(), "{:?}", node.asked());
}

/// Catches a warm only on dual emission: the sidecar the miss path or the backfill writes is
/// asked of the nodes too.
#[tokio::test]
async fn a_sidecar_the_backfill_writes_is_asked_of_every_node() {
    let h = harness();
    let (v2, _) = three_objects(&h);
    let nodes = [Node::new(Answer::Byte), Node::new(Answer::Byte)];
    let warm = warm_of(&nodes);
    let sidecars = h.sidecars.clone().with_warm(Arc::clone(&warm));

    sidecars.backfill(&v2).await.expect("backfilled");

    settle(&warm, &family(&[(1, 0, 0), (1, 0, 0)])).await;
    for node in &nodes {
        assert_eq!(node.asked(), vec![(sidecar_of(&v2), 0, 1)]);
    }
}

/// Catches a node's failure that fails the list's sidecar or keeps the other nodes from being
/// asked: the write is still `Written`, the failing node counts `failed`, the other `answered`.
#[tokio::test]
async fn a_node_that_fails_is_counted_and_fails_nothing_else() {
    let h = harness();
    let (v2, objects) = three_objects(&h);
    record_all(&h, &objects);
    let nodes = [Node::new(Answer::Fail), Node::new(Answer::Byte)];
    let warm = warm_of(&nodes);
    let sidecars = h.sidecars.clone().with_warm(Arc::clone(&warm));

    assert_eq!(sidecars.emit(&v2).await.expect("emitted"), Emitted::Written);

    settle(&warm, &family(&[(0, 1, 0), (1, 0, 0)])).await;
    assert!(
        h.objects.get(&sidecar_of(&v2)).is_some(),
        "the sidecar is stored"
    );
    for node in &nodes {
        assert_eq!(node.asked(), vec![(sidecar_of(&v2), 0, 1)]);
    }
}

/// Catches an unbounded warm, and a slow node that holds the others: with every ask of a held
/// node in flight, the next ask of it is dropped and counted, and it is not sent; the other
/// node answers every ask meanwhile. Once the held node answers, its slots serve again.
#[tokio::test]
async fn a_node_with_every_ask_in_flight_drops_the_next_and_holds_no_other() {
    let gate = Arc::new(Semaphore::new(0));
    let held = Node::new(Answer::Held(Arc::clone(&gate)));
    let free = Node::new(Answer::Byte);
    let warm = warm_of(&[held.clone(), free.clone()]);
    let keys: Vec<ObjectKey> = (0..=WARMS_IN_FLIGHT)
        .map(|i| ObjectKey::new(format!("cas/l2/{i:064x}")).expect("a key"))
        .collect();
    let all = keys.len() as u64;

    // Each ask of the free node ends before the next key is asked, so only the held node's
    // asks stay in flight; the free node's task is the last handle of each ask.
    for key in &keys {
        let free_ask = warm.ask(key).pop().expect("the free node is asked");
        free_ask.await.expect("the free node's ask ended");
    }

    settle(&warm, &family(&[(0, 0, 1), (all, 0, 0)])).await;
    assert_eq!(
        held.asked().len(),
        WARMS_IN_FLIGHT,
        "the dropped ask is not sent"
    );
    assert_eq!(free.asked().len(), keys.len());

    gate.add_permits(WARMS_IN_FLIGHT);
    let in_flight = WARMS_IN_FLIGHT as u64;
    settle(&warm, &family(&[(in_flight, 0, 1), (all, 0, 0)])).await;
    warm.ask(&keys[0]);
    settle(&warm, &family(&[(in_flight + 1, 0, 1), (all + 1, 0, 0)])).await;
}

/// Catches a family rendered with no node to count, and an endpoint that breaks the text
/// format: no nodes render nothing, and a `"` or `\` in an endpoint is escaped.
#[test]
fn a_warm_of_no_node_renders_nothing_and_an_endpoint_is_escaped() {
    let none = SidecarWarm::new(Vec::<(String, Node)>::new());
    assert_eq!(rendered(&none), "");

    let odd = SidecarWarm::new(vec![(
        "http://a\"b\\c\nd".to_owned(),
        Node::new(Answer::Byte),
    )]);
    let text = rendered(&odd);
    assert!(
        text.contains("{endpoint=\"http://a\\\"b\\\\c\\nd\",result=\"answered\"} 0\n"),
        "{text}"
    );
    assert_eq!(
        format!("{odd:?}"),
        "SidecarWarm { endpoints: [\"http://a\\\"b\\\\c\\nd\"] }"
    );
}

/// Catches a frontend whose sidecars are not warmed (`Packs::sidecars` built without the
/// packs' warm) or whose scrape leaves the warm out: a list the packs' own sidecars leave
/// unlisted and then fill has its sidecar asked of the node, and the packs' metrics carry the
/// count.
#[tokio::test]
async fn the_packs_sidecars_ask_the_nodes_of_their_warm_and_their_metrics_count_it() {
    use futures::StreamExt as _;

    use super::sidecar_tests::{File, list, object};
    use crate::large_backfill::LargeStore;

    let objects = Arc::new(kbf_objstore::MemoryStore::new(Capabilities {
        conditional_put: true,
        object_lock: false,
    }));
    let index = Arc::new(kbf_pack_index::memory::MemoryPackIndex::new(Arc::new(
        kbf_state::ManualClock::default(),
    )));
    let keys =
        kbf_pack::PackKeys::new(kbf_pack::WriterKind::Frontend, "fe1", "boot1").expect("keys");
    let node = Node::new(Answer::Byte);
    let packs = crate::Packs::new(objects, index, keys, crate::PackSettings::default())
        .expect("packs")
        .with_sidecar_warm(SidecarWarm::new(vec![(
            "http://node-0:9300".to_owned(),
            node.clone(),
        )]));
    let bytes = Bytes::from(object(17, 3));
    let key = ObjectKey::new("cas/l/cc".to_owned()).expect("a key");
    let body = futures::stream::once(async move { Ok(bytes) }).boxed();
    LargeStore::put(&packs, &key, 17, body).await.expect("held");
    let v2 = list(&[File {
        name: "c",
        key: "cas/l/cc",
        offset: 0,
        size: 17,
    }]);
    let sidecars = packs.sidecars();

    sidecars.emit(&v2).await.expect("emitted");
    sidecars.settled().await;

    let want = counts(0, 1, 0, 0);
    for _ in 0..1000 {
        if node.asked().len() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let mut text = String::new();
    for _ in 0..1000 {
        text.clear();
        packs.render_metrics(&mut text);
        if text.contains(&want) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(text.contains(&want), "{text}");
    assert_eq!(node.asked(), vec![(sidecar_of(&v2), 0, 1)]);
}

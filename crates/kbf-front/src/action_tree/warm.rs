//! The warm of a written L2 sidecar: [`SidecarWarm`] asks the S3 front of each build node's
//! tierstore for the first byte of `cas/l2/<id>` once the sidecar is in the store, so each node's
//! read cache holds the sidecar before a job's `Prepare` reads it there.
//!
//! A `Prepare` reads the tree's sidecar through its node's cache. A sidecar the frontend has just
//! written is in no cache, so without the warm the read is a GET of the cold store, which is most
//! of the preparation's time. A ranged GET of an object the node's cache does not hold reads only
//! its range from the store and then fills the whole object (up to 64 MiB) into the cache in the
//! background, and that fill ends even when the client has gone. So one GET of one byte is
//! enough: the frontend reads one byte of each node, and each node reads the sidecar from the
//! store once. Nothing is written through a node, and the cold store gets no extra write.
//!
//! The warm is best effort and bounded:
//! - The asks run on tasks of their own, so the tree's write never waits for them, and no
//!   failure of an ask fails or slows the write.
//! - Each node has at most [`WARMS_IN_FLIGHT`] asks running at once. An ask over that bound is
//!   dropped and counted, so a node that is slow or down holds no more than that, and it never
//!   holds the asks of other nodes.
//! - What a node keeps is bounded by the node: its cache's budget and its fill permits. A node
//!   with no fill free answers the byte and keeps nothing, and its job's `Prepare` reads the store
//!   as before.
//!
//! Each ask is counted once in `kbf_l2_sidecar_warms_total`, labelled with the node's endpoint
//! and how the ask ended: `answered` (the node answered the byte), `failed` (it answered an
//! error, or did not answer in time) or `dropped` (its asks were all in flight).

use std::fmt::Write as _;
use std::sync::Arc;

use futures::future::BoxFuture;
use kbf_objstore::{ByteRange, ObjectKey, ObjectStore, ObjectStoreError};
use tokio::sync::Semaphore;

use crate::metrics::{Counter, Families};

/// The most asks of one node that run at once. Each holds one connection and a byte, and a
/// sidecar is written at most once per tree, so 32 is far more than the frontend writes in the
/// time an ask takes. The bound exists for a node that is slow or down.
pub(crate) const WARMS_IN_FLIGHT: usize = 32;

/// The asks of a sidecar's first byte, of the S3 fronts of the build nodes' tierstores. A clone
/// is not needed: share it in an [`Arc`].
pub struct SidecarWarm {
    nodes: Vec<Node>,
}

/// One node: its endpoint, how to ask it for a key's first byte, its slots and its counts.
struct Node {
    endpoint: String,
    ask: Ask,
    slots: Arc<Semaphore>,
    counts: Arc<Counts>,
}

/// Reads the first byte of a key of one node's front.
type Ask = Box<dyn Fn(ObjectKey) -> BoxFuture<'static, Result<(), ObjectStoreError>> + Send + Sync>;

/// How the asks of one node ended.
#[derive(Debug, Default)]
struct Counts {
    answered: Counter,
    failed: Counter,
    dropped: Counter,
}

impl std::fmt::Debug for SidecarWarm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let endpoints: Vec<&str> = self
            .nodes
            .iter()
            .map(|node| node.endpoint.as_str())
            .collect();
        f.debug_struct("SidecarWarm")
            .field("endpoints", &endpoints)
            .finish()
    }
}

impl SidecarWarm {
    /// The warm of `nodes`: each the endpoint it is counted under and the store of that node's
    /// S3 front, in front of the bucket the sidecars are written to. Starts nothing and sends
    /// nothing.
    #[must_use]
    pub fn new<S: ObjectStore>(nodes: Vec<(String, S)>) -> Self {
        let nodes = nodes
            .into_iter()
            .map(|(endpoint, store)| Node {
                endpoint,
                ask: first_byte_of(store),
                slots: Arc::new(Semaphore::new(WARMS_IN_FLIGHT)),
                counts: Arc::default(),
            })
            .collect();
        Self { nodes }
    }

    /// Asks every node for the first byte of `key`, each on a task of its own on the current
    /// Tokio runtime; returns at once, with a handle of each task, which ends once its ask is
    /// counted. Dropping the handles leaves the asks running. A node whose asks are all in flight
    /// is not asked, and the ask is counted `dropped`.
    pub fn ask(&self, key: &ObjectKey) -> Vec<tokio::task::JoinHandle<()>> {
        let mut asks = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let Ok(slot) = Arc::clone(&node.slots).try_acquire_owned() else {
                node.counts.dropped.add(1);
                continue;
            };
            let asked = (node.ask)(key.clone());
            let counts = Arc::clone(&node.counts);
            let (endpoint, key) = (node.endpoint.clone(), key.clone());
            asks.push(tokio::spawn(async move {
                match asked.await {
                    Ok(()) => counts.answered.add(1),
                    Err(error) => {
                        counts.failed.add(1);
                        tracing::debug!(%endpoint, %key, %error, "a node did not answer the warm of a sidecar");
                    }
                }
                drop(slot);
            }));
        }
        asks
    }

    /// Appends `kbf_l2_sidecar_warms_total` to `out`; nothing when there are no nodes.
    pub fn render(&self, out: &mut String) {
        if self.nodes.is_empty() {
            return;
        }
        let mut families = Families(std::mem::take(out));
        let name = "kbf_l2_sidecar_warms_total";
        families.head(
            name,
            "counter",
            "Asks of the first byte of a written L2 sidecar, of the S3 front of each build node's \
             tierstore, so that its cache fills the sidecar: by node endpoint, and by how the ask \
             ended: answered, failed, or dropped (the node's asks were all in flight)",
        );
        for node in &self.nodes {
            let endpoint = label(&node.endpoint);
            for (result, counter) in [
                ("answered", &node.counts.answered),
                ("failed", &node.counts.failed),
                ("dropped", &node.counts.dropped),
            ] {
                let _ = writeln!(
                    families.0,
                    "{name}{{endpoint=\"{endpoint}\",result=\"{result}\"}} {}",
                    counter.get()
                );
            }
        }
        *out = families.0;
    }
}

/// How to ask `store` for the first byte of a key; what the byte is does not matter.
fn first_byte_of<S: ObjectStore>(store: S) -> Ask {
    let store = Arc::new(store);
    Box::new(move |key: ObjectKey| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            match ByteRange::new(0, 1) {
                Some(first) => store.get_range(&key, first).await.map(drop),
                None => Err(ObjectStoreError::Unsupported("a read of no bytes")),
            }
        })
    })
}

/// `value` as the value of a Prometheus label: `\`, `"` and a line feed escaped.
fn label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

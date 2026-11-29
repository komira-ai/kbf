//! The objects of a bundle published several at a time: up to sixteen of their length checks and
//! writes are in flight at once, and the root is written once every other object is stored.
//!
//! The store holds every length check it is asked, once begun, until sixteen have begun: a
//! publish that asks one at a time never gets an answer, and one that asks sixteen at once has
//! to wait, with its calls full, for any of them to end.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use futures::StreamExt as _;
use futures::future::BoxFuture;
use kbf_front::base_publish::publish;
use kbf_front::large_backfill::LargeStore;
use kbf_objstore::{BodyStream, ObjectKey, ObjectStoreError};
use kbf_tree_bundle::{Dir, Facts, Node, Writer, file_name};
use tokio::sync::watch;

use super::{COMMIT, PLATFORM, install_as, key, retry, scratch};

/// The publish's calls in flight at once (`base_publish`'s `IN_FLIGHT`).
const IN_FLIGHT: usize = 16;

#[derive(Default)]
struct State {
    objects: BTreeMap<String, usize>,
    /// The length checks begun so far.
    begun: usize,
    /// The length checks begun and not yet answered.
    in_flight: usize,
    /// The most of them at once.
    most: usize,
    /// The keys written, in the order their writes ended.
    writes: Vec<String>,
}

/// A store in memory whose length checks are held until [`IN_FLIGHT`] of them have begun.
struct Gated {
    state: Mutex<State>,
    open: watch::Sender<bool>,
}

impl Gated {
    fn new() -> Self {
        Self {
            state: Mutex::default(),
            open: watch::Sender::new(false),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl LargeStore for Gated {
    fn len<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>> {
        Box::pin(async move {
            let begun = {
                let mut state = self.state();
                state.begun += 1;
                state.in_flight += 1;
                state.most = state.most.max(state.in_flight);
                state.begun
            };
            if begun >= IN_FLIGHT {
                self.open.send_replace(true);
            }
            let mut open = self.open.subscribe();
            open.wait_for(|open| *open)
                .await
                .expect("the store is there");
            let mut state = self.state();
            state.in_flight -= 1;
            Ok(state.objects.get(key.as_str()).map(|n| *n as u64))
        })
    }

    fn put<'a>(
        &'a self,
        key: &'a ObjectKey,
        _len: u64,
        mut body: BodyStream,
    ) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        Box::pin(async move {
            let mut got = 0;
            while let Some(piece) = body.next().await {
                got += piece?.len();
            }
            let mut state = self.state();
            state.objects.insert(key.to_string(), got);
            state.writes.push(key.to_string());
            Ok(())
        })
    }
}

/// Asserts that a bundle of more objects than the publish has calls in flight is published with
/// sixteen length checks in flight at once, never more, every object written, and the root last.
/// Catches: a publish that makes its thousands of calls one at a time, which held a frontend's
/// start (and its health check) for tens of minutes while the store was busy, until the
/// orchestrator rolled the release back; and one that does not bound them.
#[tokio::test]
async fn the_calls_are_made_sixteen_at_a_time_and_the_root_last() {
    let dir = scratch("base-publish-in-flight");
    let mut root = Dir::new();
    let files: Vec<Vec<u8>> = (0..IN_FLIGHT * 2 + 3)
        .map(|n| format!("file {n}\n").into_bytes())
        .collect();
    for (n, bytes) in files.iter().enumerate() {
        root.insert(&format!("f{n:02}"), Node::file(bytes, false));
    }
    let built = root.build().expect("a tree");
    let facts = Facts {
        commit: COMMIT.to_owned(),
        platform: PLATFORM.to_owned(),
        root: built.root.clone(),
        entries: built.entries,
        depth: built.depth as u64,
        normalised: Vec::new(),
    };
    let mut writer = Writer::new(Vec::new(), &facts).expect("a bundle");
    let objects: Vec<&[u8]> = files
        .iter()
        .map(Vec::as_slice)
        .chain(built.manifests.iter().map(|(_, bytes)| bytes.as_slice()))
        .collect();
    for bytes in &objects {
        writer.object(bytes).expect("written");
    }
    let bytes = writer.finish().expect("finished");
    install_as(&dir, &file_name(COMMIT, PLATFORM), &bytes, &bytes);
    let store = Arc::new(Gated::new());

    let published = publish(&dir, COMMIT, PLATFORM, store.clone(), true, &retry())
        .await
        .expect("published");

    assert_eq!(published.written, objects.len() as u64);
    assert_eq!(published.held, 0);
    let state = store.state();
    assert_eq!(state.begun, objects.len());
    assert_eq!(state.most, IN_FLIGHT);
    assert_eq!(state.writes.len(), objects.len());
    assert_eq!(state.writes.last(), Some(&key(&built.root)));
}

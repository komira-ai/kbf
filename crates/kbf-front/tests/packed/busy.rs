//! A burst of blob reads that takes every connection of the pack index: a read past the
//! connections waits its turn and is served, where the state store's pool, left to itself,
//! fails it "state store busy" once it has waited the pool's checkout wait. The index is a
//! stand-in of the state store's pool ([`Crowded`]) behind the queue a frontend puts its calls
//! in ([`Queued`]); the stand-in clock moves only when the test moves it, and the test waits
//! for events (reads holding connections, a read beginning its wait), never for time.

use std::num::NonZeroU32;
use std::sync::Arc;

use bytes::Bytes;
use kbf_front::{PackSettings, Packs};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::PackIndex;
use kbf_pack_index::crowded::{CHECKOUT_WAIT, Crowded, Ticks};
use kbf_pack_index::queue::Queued;
use kbf_pack_index::share::{ServerLimits, Share};
use kbf_types::Digest;

use crate::support::{Spy, blob};

/// The connections of the stand-in pool: the state store's default pool.
const PLACES: usize = 8;

/// The share of a server that leaves the index [`PLACES`] connections: 19 less 3 reserved, one
/// frontend, and the state store's own pool of 8.
fn share() -> Share {
    let server = ServerLimits {
        max_connections: 19,
        reserved: 3,
    };
    Share::of(server, NonZeroU32::MIN, 8).expect("room for the index")
}

/// Packs over a queued stand-in pool, holding the blobs `texts`.
async fn packs(
    texts: &[String],
) -> (
    Packs,
    Arc<Queued<Crowded>>,
    Arc<Ticks>,
    Vec<(Digest, Bytes)>,
) {
    let ticks = Arc::new(Ticks::default());
    let crowded = Crowded::new(PLACES, Arc::clone(&ticks));
    let queued = Arc::new(Queued::new(crowded, share(), ticks.clone()));
    let index: Arc<dyn PackIndex> = queued.clone();
    let keys = PackKeys::new(WriterKind::Frontend, "fe1", "boot1").expect("keys");
    let store = Arc::new(Spy::new());
    let packs = Packs::new(store, index, keys, PackSettings::default()).expect("packs");
    let blobs: Vec<(Digest, Bytes)> = texts.iter().map(|text| blob(text)).collect();
    packs.put(blobs.clone()).await.expect("stored");
    (packs, queued, ticks, blobs)
}

/// Runs `wait`, which blocks, off the runtime's workers and waits for it.
async fn blocking(wait: impl FnOnce() + Send + 'static) {
    tokio::task::spawn_blocking(wait)
        .await
        .expect("the wait ends");
}

/// Asserts that a read that finds every connection of the pack index in use waits its turn,
/// past the state store's checkout wait by the stand-in clock, and is served the blob once a
/// connection comes back, and that the reads holding the connections are served too; that the
/// wait is counted, with the time it took, among the families a frontend's scrape renders,
/// beside the share the connections came from; and that the pool never had more reads than
/// connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_past_every_connection_waits_its_turn_and_is_served() {
    let texts: Vec<String> = (0..=PLACES).map(|n| format!("blob {n}")).collect();
    let (packs, queued, ticks, blobs) = packs(&texts).await;
    let (late, holding) = blobs.split_last().expect("blobs");
    queued.inner().hold(PLACES);
    let holders: Vec<_> = holding
        .iter()
        .map(|(digest, _)| {
            let (packs, digest) = (packs.clone(), *digest);
            tokio::spawn(async move { packs.read(&digest).await })
        })
        .collect();
    let crowd = Arc::clone(&queued);
    blocking(move || crowd.inner().wait_held(PLACES)).await;

    let seen = ticks.reads();
    let read = {
        let (packs, digest) = (packs.clone(), late.0);
        tokio::spawn(async move { packs.read(&digest).await })
    };
    let clock = Arc::clone(&ticks);
    blocking(move || clock.wait_past(seen)).await;
    ticks.advance(CHECKOUT_WAIT + std::time::Duration::from_secs(1));
    queued.inner().tick();
    queued.inner().let_go(1);
    // The rest are let go before anything is asserted, so that a failed assertion leaves no
    // read blocked in the stand-in (the runtime waits for its blocking threads as it ends).
    queued.inner().let_go(PLACES - 1);

    let read = read.await.expect("the read ends");
    assert_eq!(
        read.map_err(|status| status.message().to_owned()),
        Ok(Some(late.1.clone()))
    );
    for (holder, (_, bytes)) in holders.into_iter().zip(holding) {
        let served = holder.await.expect("the holder ends").expect("served");
        assert_eq!(served, Some(bytes.clone()));
    }
    assert_eq!(queued.inner().most_in_use(), PLACES);
    let mut scrape = String::new();
    Packs::render_metrics_of(Some(&packs), &mut scrape);
    for line in [
        "kbf_pack_index_connections 8",
        "kbf_pack_index_server_max_connections 19",
        "kbf_pack_index_server_reserved_connections 3",
        "kbf_pack_index_frontends 1",
        "kbf_pack_index_store_connections 8",
        "kbf_pack_index_open 8",
        "kbf_pack_index_in_use 0",
        "kbf_pack_index_waiting 0",
        "kbf_pack_index_waits_total 1",
        "kbf_pack_index_wait_seconds_total 11",
        "kbf_pack_index_refused_total 0",
        "kbf_pack_index_coalesced_total 0",
    ] {
        assert!(scrape.lines().any(|l| l == line), "{line} in:\n{scrape}");
    }
}

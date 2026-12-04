//! K5, a large blob's put cut: a blob over the packs' limit is its own object, `cas/l/<sha256>`,
//! in the store the farm writes it to (SeaweedFS, when the driver has it). Its put is cut, by the
//! store's connection or by the client, and no object of the wrong length may stay in its place:
//! FindMissingBlobs reports the blob missing until it is whole, and an upload of it again
//! replaces what the cut left. A frontend once left 0-byte objects there, and every action naming
//! them failed.

use crate::fail::{Fail, Outcome, check, check_eq};
use crate::proxy::{Fault, Keys, Rule};
use crate::reapi::{self, Blob, pattern};
use crate::rig::{Rig, Running, Setup};
use crate::store::Store;
use crate::wait::{PROMPT, until};

/// The blob: past the packs' limit (64 MiB), so it is an object of its own.
const SIZE: usize = (64 << 20) + 1024;

/// The ByteStream messages a cut client sends before it stops (of 65).
const SENT: usize = 8;

/// The store of the case: SeaweedFS when the driver has it, else the S3 service of this process,
/// which keeps what came of a cut put as SeaweedFS does.
async fn store(setup: &Setup, case: &str) -> Outcome<Store> {
    match &setup.weed {
        Some(weed) => Store::seaweed(weed, &setup.scratch.join(case).join("seaweedfs")).await,
        None => Store::fake(true).await,
    }
}

/// After the cut: once FindMissingBlobs and the store agree (the blob is held and its object
/// whole, or it is missing), uploads it again, which replaces what the cut left; then the object
/// must be the blob's length, its bytes read back must be the blob's, FindMissingBlobs must name
/// nothing, and an action with it as an input must be taken.
async fn replaced(rig: &Rig, running: &Running, blob: &Blob) -> Outcome {
    let key = format!("cas/l/{}", blob.digest.hash);
    let whole = Some(blob.data.len() as u64);
    let agreed = until(
        PROMPT,
        "FindMissingBlobs agreeing with the store",
        async || {
            let lacked = running.client.missing(std::slice::from_ref(blob)).await?;
            let held = rig.store.length(&key).await?;
            // Missing, or held and whole: either way they agree.
            let agree = lacked.len() + usize::from(held == whole);
            Ok((agree > 0).then_some(()))
        },
    )
    .await;
    let held = rig.store.length(&key).await?;
    agreed.map_err(|f| {
        Fail::new(format!(
            "{f}: FindMissingBlobs says the blob is held while {} holds {key} as {held:?} bytes \
             of {}",
            rig.store.name(),
            blob.data.len()
        ))
    })?;
    running.client.write(blob).await.map_err(|s| {
        Fail::new(format!(
            "the upload again was refused {:?}: {}",
            s.code(),
            s.message()
        ))
    })?;
    let held = rig.store.length(&key).await?;
    check_eq(
        &held,
        &whole,
        &format!("the length of {key} after the upload again"),
    )?;
    let read = running.client.read(blob).await?;
    check(read == blob.data, "the blob read back is not the blob")?;
    let lacked = running.client.missing(std::slice::from_ref(blob)).await?;
    check_eq(
        &lacked,
        &Vec::new(),
        "FindMissingBlobs after the upload again",
    )?;
    let built = reapi::action("reads the large blob", vec![blob.clone()]);
    let small = &built.blobs[1..];
    running.client.upload(small).await?;
    let executed = running.client.execute(&built.action).await?;
    reapi::taken(executed, "an Execute with the large blob as an input")?;
    rig.job(0).await.map(drop)
}

/// Asserts that when the store's connection is cut before the first byte of the blob's put,
/// no object of the wrong length stays under `cas/l/<sha256>`: FindMissingBlobs names the blob
/// while the store's object is not whole, an upload again replaces it, and the blob reads back
/// whole and runs as an input.
///
/// Catches a put without a length or checksum bound (a store that keeps a cut body keeps 0
/// bytes), and a frontend that takes the object's presence for the blob's (a 0-byte object
/// reported held, and every action that read it failing).
pub(super) async fn cut_store(setup: &Setup) -> Outcome {
    let store = store(setup, "large-put-cut-store").await?;
    let rig = Rig::new(setup, "large-put-cut-store", store, 0).await?;
    let running = rig.start(&["--pack-store-retry-budget-secs=0"]).await?;
    let blob = Blob::raw(pattern(SIZE, 5));
    let key = format!("cas/l/{}", blob.digest.hash);
    rig.proxy
        .add(Rule::on(Some("PUT"), Keys::Named(vec![key]), Fault::CutBody).times(1));
    // With no retry of a store call, the upload ends with the cut; what it answers is not the
    // contract, what stays in the store and what FindMissingBlobs says are.
    let _answered = running.client.write(&blob).await;
    check_eq(
        &rig.proxy.unspent(),
        &Vec::new(),
        "the cut the put did not meet",
    )?;
    replaced(&rig, &running, &blob).await
}

/// Asserts the same as [`cut_store`] when the client stops in the middle of the upload, its
/// call dropped once the frontend's put of the object has begun.
///
/// Catches a frontend that ends a put whose client went away as a whole object (the store keeps
/// the part that came), or leaves it held.
pub(super) async fn cut_client(setup: &Setup) -> Outcome {
    let store = store(setup, "large-put-cut-client").await?;
    let rig = Rig::new(setup, "large-put-cut-client", store, 0).await?;
    let running = rig.start(&[]).await?;
    let blob = Blob::raw(pattern(SIZE, 6));
    let key = format!("cas/l/{}", blob.digest.hash);
    let begun = until(PROMPT, "the put of the object begun", async || {
        let seen = rig.proxy.seen();
        Ok(seen
            .iter()
            .any(|s| s.method == "PUT" && s.key == key)
            .then_some(()))
    });
    running
        .client
        .write_cut(&blob, SENT, async { drop(begun.await) })
        .await;
    let put = rig
        .proxy
        .seen()
        .iter()
        .any(|s| s.method == "PUT" && s.key == key);
    check(
        put,
        "the frontend began no put of the object before the client stopped",
    )?;
    replaced(&rig, &running, &blob).await
}

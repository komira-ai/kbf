//! The cells of the base tree's objects: hashed as the frontend publishes a listed tree and
//! handed back, then recorded in a task of their own. Every tree list names the whole base tree,
//! so a list's L2 sidecar is written at its write only once they are.

use kbf_front::action_tree::Sidecars;
use kbf_pack_index::PackIndex;
use kbf_pack_index::cells::ObjectCells;
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_state::ManualClock;

use super::*;

/// The cells of `bytes`, by tierstore's own hasher.
fn cells_of(bytes: &[u8]) -> ObjectCells {
    let cells = tierstore_list::PackCells::of(bytes);
    ObjectCells {
        size: cells.size,
        digests: cells.digests,
    }
}

/// Asserts that a listed publish hands back the cells of every object of the bundle under its
/// key `cas/l/<sha256>`, as tierstore hashes its bytes, and records none itself; that recording
/// them later records every one, and that the cells of a second publish of the same release
/// record none: each is recorded already. Catches: the base tree's objects left with no cells,
/// which leaves every tree list over the base with no sidecar at its write; cells keyed by
/// another key than the one a list names; a publish that waits on the pack index; and cells
/// recorded again on every start.
#[tokio::test]
async fn a_listed_publish_hands_back_the_cells_of_every_object_and_they_are_recorded_once() {
    let dir = scratch("base-publish-cells");
    let release = standard(b"kbf-task of the cells");
    install(&dir, &release);
    let store = Arc::new(Bucket::default());
    let index = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
    let sidecars = Sidecars::new(index.clone(), store.clone());

    let published = run(&dir, &store).await.expect("published");

    let keys: Vec<String> = release.objects.iter().map(|(hex, _)| key(hex)).collect();
    let expected: BTreeMap<String, ObjectCells> = (release.objects.iter())
        .map(|(hex, bytes)| (key(hex), cells_of(bytes)))
        .collect();
    assert_eq!(published.cells, expected);
    let none: Vec<Option<ObjectCells>> = vec![None; keys.len()];
    assert_eq!(
        index.object_cells(&keys).expect("cells"),
        none,
        "the publish records nothing"
    );

    sidecars
        .record_missing_later(published.cells)
        .await
        .expect("the task ended");

    let recorded: Vec<Option<ObjectCells>> = expected.values().cloned().map(Some).collect();
    let sorted: Vec<String> = expected.keys().cloned().collect();
    assert_eq!(index.object_cells(&sorted).expect("cells"), recorded);
    let again = run(&dir, &store).await.expect("published again");
    let recorded_again = sidecars
        .record_missing(again.cells)
        .await
        .expect("recorded");
    assert_eq!(recorded_again, 0, "every object has its cells");
    let mut text = String::new();
    sidecars.counters().render(&mut text);
    let line = format!("kbf_l2_cells_recorded_total {}\n", release.objects.len());
    assert!(text.contains(&line), "{text}");
}

/// Asserts that a listed base tree holding an empty file (its `kbf-task` here) hands back the
/// empty object's cells as size 0 with no digest, and that recording them records the cells of
/// every other object of the bundle and none for the empty one. Catches: one empty file of the
/// base tree failing the whole record ("an object of no bytes has no cells"), which left the
/// objects sorted after it with no cells.
#[tokio::test]
async fn a_base_tree_with_an_empty_file_records_the_cells_of_every_other_object() {
    let dir = scratch("base-publish-cells-empty");
    let release = standard(b"");
    install(&dir, &release);
    let store = Arc::new(Bucket::default());
    let index = Arc::new(MemoryPackIndex::new(Arc::new(ManualClock::default())));
    let sidecars = Sidecars::new(index.clone(), store.clone());
    let empty = key(&sha(b""));

    let published = run(&dir, &store).await.expect("published");
    assert_eq!(published.cells.get(&empty), Some(&ObjectCells::default()));

    sidecars
        .record_missing_later(published.cells)
        .await
        .expect("the task ended");

    let others: BTreeMap<String, ObjectCells> = (release.objects.iter())
        .filter(|(_, bytes)| !bytes.is_empty())
        .map(|(hex, bytes)| (key(hex), cells_of(bytes)))
        .collect();
    let keys: Vec<String> = others.keys().cloned().collect();
    assert!(
        keys.iter().any(|other| *other > empty),
        "the bundle has an object sorted after the empty one: {keys:?}"
    );
    let recorded: Vec<Option<ObjectCells>> = others.values().cloned().map(Some).collect();
    assert_eq!(index.object_cells(&keys).expect("cells"), recorded);
    assert_eq!(index.object_cells(&[empty]).expect("cells"), vec![None]);
    let mut text = String::new();
    sidecars.counters().render(&mut text);
    let line = format!("kbf_l2_cells_recorded_total {}\n", others.len());
    assert!(text.contains(&line), "{text}");
}

/// Asserts that a publish not asked to list hashes no cells: it hands back none. Catches: a
/// frontend that does not list its base paying for the cells' hashing.
#[tokio::test]
async fn an_unlisted_publish_hands_back_no_cells() {
    let dir = scratch("base-publish-no-cells");
    let release = standard(b"kbf-task of no cells");
    install(&dir, &release);
    let store = Arc::new(Bucket::default());

    let published = publish(&dir, COMMIT, PLATFORM, store.clone(), false, &retry())
        .await
        .expect("published");

    assert!(published.cells.is_empty());
    assert_eq!(published.written, release.objects.len() as u64);
}

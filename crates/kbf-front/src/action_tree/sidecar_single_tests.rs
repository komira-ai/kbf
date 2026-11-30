//! The cells of a whole object of one cell, derived from the list: dual emission and the fill
//! write the sidecar of a list of such objects with no recorded cells and read none of them,
//! only a span that is the whole object under its own key gives cells, and the operator's
//! backfill still reads each one.

use std::borrow::Cow;
use std::time::Duration;

use kbf_pack_index::PackIndex as _;
use sha2::{Digest as _, Sha256};
use tierstore_list::{CELL_BYTES, PackCells, PackInfo, TreeListL2};

use super::sidecar::{Backfilled, Emitted, SidecarError};
use super::sidecar_tests::{Harness, cells_of, harness, locked, object, sidecar_of, tree_of};
use super::tstree::{Child, Item, RANGE_MERGE_GAP, encode};

/// A file of a test list: its name, the key and offset its bytes are at, its size and the
/// SHA-256 the list gives it.
struct Named {
    name: &'static str,
    key: String,
    offset: u64,
    size: u64,
    sha256: [u8; 32],
}

/// The key `cas/l/<sha256 of bytes>`.
fn whole_key(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("cas/l/{hex}")
}

/// `bytes` held whole under their own key, and the file `name` of all of them.
fn whole(h: &Harness, name: &'static str, bytes: &[u8]) -> Named {
    let key = whole_key(bytes);
    h.objects.hold(&key, bytes.to_vec());
    Named {
        name,
        key,
        offset: 0,
        size: bytes.len() as u64,
        sha256: Sha256::digest(bytes).into(),
    }
}

/// The version 2 list of a root holding `files`, as the writer encodes it.
fn list(files: &[Named]) -> Vec<u8> {
    let children = |root: bool| -> Vec<Child<'_, bool>> {
        if !root {
            return Vec::new();
        }
        files
            .iter()
            .map(|file| Child {
                name: file.name,
                item: Item::File {
                    mode: 0o644,
                    size: file.size,
                    sha256: file.sha256,
                    source: Some((Cow::Borrowed(file.key.as_str()), file.offset)),
                },
            })
            .collect()
    };
    encode(true, children, RANGE_MERGE_GAP, usize::MAX).expect("a list")
}

/// The sidecar `tierstore_list` makes of `v2` with the cells of the bytes each key holds in
/// the harness's store.
fn expected_sidecar(h: &Harness, v2: &[u8]) -> Vec<u8> {
    tierstore_list::sidecar_from_v2(v2, |key| {
        h.objects.get(key).map(|bytes| PackInfo {
            cells: PackCells::of(&bytes),
            upload_part_size: 0,
            shared: false,
        })
    })
    .expect("a sidecar")
}

/// The unlisted rows of the index.
fn unlisted(h: &Harness) -> usize {
    h.index
        .unlisted(Duration::from_secs(60), None, 10)
        .expect("rows")
        .len()
}

/// Catches dual emission that writes a sidecar only when every key has recorded cells, which
/// leaves a list of whole objects stored before cells were recorded with none at its write:
/// a list of three whole objects of 1 byte, 17 bytes and exactly one cell (1 MiB), none with
/// recorded cells, gets the sidecar their own bytes make at its write, reads no object,
/// records no cells and leaves no unlisted row.
#[tokio::test]
async fn a_list_of_whole_objects_of_one_cell_gets_its_sidecar_at_its_write_reading_none() {
    let h = harness();
    let files = [
        whole(&h, "one", &object(1, 1)),
        whole(&h, "small", &object(17, 2)),
        whole(&h, "cell", &object(CELL_BYTES, 3)),
    ];
    let v2 = list(&files);

    let emitted = h.sidecars.emit(&v2).await.expect("emitted");

    assert_eq!(emitted, Emitted::Written);
    let sidecar = h
        .objects
        .get(&sidecar_of(&v2))
        .expect("the sidecar is stored");
    assert_eq!(&sidecar[..], &expected_sidecar(&h, &v2)[..]);
    let opened = TreeListL2::open_sidecar(Some(&sidecar[..]), &tree_of(&v2)).expect("it opens");
    assert_eq!(opened.projection_digest(), tree_of(&v2));
    assert!(locked(&h.objects.reads).is_empty(), "no object is read");
    assert_eq!(
        locked(&h.objects.heads).clone(),
        vec![sidecar_of(&v2)],
        "only the sidecar is looked for"
    );
    let keys: Vec<String> = files.iter().map(|file| file.key.clone()).collect();
    assert_eq!(
        h.index.object_cells(&keys).expect("cells"),
        vec![None, None, None],
        "nothing is recorded"
    );
    assert_eq!(unlisted(&h), 0);
}

/// Catches cells derived for a span that is not the whole object under its own key: a whole
/// object one byte over a cell, a prefix of a whole object (its SHA-256 is not the key's), a
/// span past the start of one (with the key's SHA-256), a key under `cas/l/` that is not a SHA-256, and a pack key, none
/// with recorded cells, are each missing; the one whole object of one cell beside them is not.
#[tokio::test]
async fn only_a_span_that_is_the_whole_object_under_its_key_gives_cells() {
    let h = harness();
    let over = whole(&h, "over", &object(CELL_BYTES + 1, 4));
    let full = object(40, 5);
    let held = whole(&h, "held", &full);
    let prefix = Named {
        name: "prefix",
        size: 10,
        sha256: Sha256::digest(&full[..10]).into(),
        ..whole(&h, "prefix", &full)
    };
    // The key's own SHA-256, at an offset past 0.
    let tail = Named {
        name: "tail",
        offset: 30,
        size: 10,
        ..whole(&h, "tail", &object(40, 6))
    };
    h.objects.hold("cas/l/cc", object(3, 7));
    let not_hex = Named {
        name: "not-hex",
        key: "cas/l/cc".to_owned(),
        offset: 0,
        size: 3,
        sha256: Sha256::digest(object(3, 7)).into(),
    };
    let packed_bytes = object(8, 8);
    h.objects.hold("cas/f/w/b/9", packed_bytes.clone());
    let packed = Named {
        name: "packed",
        key: "cas/f/w/b/9".to_owned(),
        offset: 0,
        size: 8,
        sha256: Sha256::digest(&packed_bytes).into(),
    };
    let v2 = list(&[over, prefix, tail, not_hex, packed]);

    let emitted = h.sidecars.emit(&v2).await.expect("emitted");

    assert_eq!(emitted, Emitted::Unlisted { missing: 5 });
    assert!(h.objects.get(&sidecar_of(&v2)).is_none(), "no sidecar");
    assert_eq!(unlisted(&h), 1);

    let alone = list(&[held]);
    assert_eq!(
        h.sidecars.emit(&alone).await.expect("emitted"),
        Emitted::Written,
        "the whole object of one cell beside them gives cells"
    );
}

/// Catches cells derived from a list the reader's walk refuses: a list naming the same whole
/// object of one cell under two equal names, which `TreeListV2::open` takes and its walk
/// refuses, derives nothing and is left unlisted for its one key.
#[tokio::test]
async fn a_list_the_readers_walk_refuses_derives_no_cells() {
    let h = harness();
    let bytes = object(5, 9);
    let v2 = list(&[whole(&h, "same", &bytes), whole(&h, "same", &bytes)]);
    tierstore::TreeListV2::open(&v2).expect("the list opens");

    let emitted = h.sidecars.emit(&v2).await.expect("emitted");

    assert_eq!(emitted, Emitted::Unlisted { missing: 1 });
}

/// Catches a fill that reads the whole objects of one cell it could derive, the cost that kept
/// lists of many such objects waiting: a list of one whole object over a cell and one of one
/// cell is unlisted at its write; its fill reads only the larger one, once, records its cells
/// and not the smaller one's, and writes the sidecar their bytes make.
#[tokio::test]
async fn the_fill_reads_only_the_objects_whose_cells_it_cannot_derive() {
    let mut h = harness();
    h.sidecars = h.sidecars.clone().with_fills(1 << 20);
    let large = object(CELL_BYTES + 1, 10);
    let small = object(100, 11);
    let files = [whole(&h, "large", &large), whole(&h, "small", &small)];
    let v2 = list(&files);

    let emitted = h.sidecars.emit(&v2).await.expect("emitted");
    assert_eq!(emitted, Emitted::Unlisted { missing: 1 });
    h.sidecars.settled().await;

    let sidecar = h
        .objects
        .get(&sidecar_of(&v2))
        .expect("the fill wrote the sidecar");
    assert_eq!(&sidecar[..], &expected_sidecar(&h, &v2)[..]);
    assert_eq!(h.objects.read_of(&files[0].key), large.len() as u64);
    assert_eq!(
        h.objects.read_of(&files[1].key),
        0,
        "the small one is not read"
    );
    let keys = [files[0].key.clone(), files[1].key.clone()];
    assert_eq!(
        h.index.object_cells(&keys).expect("cells"),
        vec![Some(cells_of(&large)), None]
    );
    assert_eq!(unlisted(&h), 0);
}

/// Catches an operator's backfill that takes a whole object of one cell from the list and so
/// writes the sidecar of a tree whose object the store lost: it reads each such object, and one
/// the store does not have is lost.
#[tokio::test]
async fn the_backfill_still_reads_a_whole_object_of_one_cell_and_finds_it_lost() {
    let h = harness();
    let bytes = object(64, 12);
    let file = whole(&h, "kept", &bytes);
    let kept = file.key.clone();
    let v2 = list(&[file]);

    let done = h.sidecars.backfill(&v2).await.expect("backfilled");

    assert_eq!(
        done,
        Backfilled {
            objects_read: 1,
            bytes_read: 64
        }
    );
    let lost_bytes = object(65, 13);
    let lost = whole(&h, "lost", &lost_bytes);
    let lost_key = lost.key.clone();
    locked(&h.objects.held).remove(&lost_key);
    let other = list(&[lost]);
    let error = h.sidecars.backfill(&other).await.expect_err("lost");
    assert!(
        matches!(&error, SidecarError::Lost { key } if *key == lost_key),
        "{error:?}"
    );
    assert!(h.objects.get(&sidecar_of(&other)).is_none(), "no sidecar");
    assert_eq!(h.objects.read_of(&kept), 64);
}
